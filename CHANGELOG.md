# Changelog

## 2.2.0

### Features

- Removed the hard `4096`-token `max_tokens` cap on LLM and agent requests and
  added full output-limit and truncation control (#206, #207). Before, requests
  without `:max-tokens` sent `4096` to every provider, which truncated long
  responses and large tool calls, and `defagent` / `agent/run` had no
  `:max-tokens`, `:temperature`, `:timeout`, or `:on-max-tokens` options.
  Requests now omit `max_tokens` when unset on providers that allow it, and
  Anthropic uses the model's catalog output limit (capped at `16384` by default
  for non-streaming calls, with automatic internal SSE streaming when a larger
  `:max-tokens` is requested). Added `(llm/model-info model)` /
  `(llm/model-info provider model)` backed by the embedded `models.dev` catalog,
  `(agent/max-tokens agent)`, per-agent and per-run `:max-tokens`,
  `:temperature`, `:reasoning-effort`, `:timeout`, and `:on-max-tokens`
  (`:return`, `:continue`, `:error`). Truncated tool calls are detected and
  returned to the model as a retryable tool error instead of failing or running
  with partial JSON. The 3-arg `agent/run` result map now includes
  `:stop-reason`.
- Added automatic long-context management and compaction to `agent/run` (#210).
  Large tool results are bounded inline before entering history (default `51200`
  bytes and `2000` lines, keeping head and tail with an omitted-size notice;
  configurable with `:max-tool-result-bytes` and `:max-tool-result-lines`, or
  `nil` for unlimited). The agent loop tracks context usage from provider
  `prompt_tokens` plus a conservative trailing-delta estimate and compacts older
  messages before hitting the model's context window or on provider overflow
  errors and silent overflows (up to 2 reactive retries). Compaction preserves
  tool-call / tool-result pairs, tries the live conversation prefix first to
  reuse warm prompt caches, and falls back to flat-text progressive shrinking
  while preserving the opening user prompt. Added `:compaction`,
  `:context-window`, `:compact-at`, `:keep-recent-tokens`, `:num-ctx` (Ollama
  `options.num_ctx`), `:on-compact`, and `:compactions` in the 3-arg result map.
- Added provider prompt caching, cache-aware cost accounting, Ollama
  `:keep-alive`, and idle stream timeouts (#209). Multi-turn and shared-prefix
  calls (`agent/run`, `llm/chat` with `:tools`, `conversation/say`,
  `conversation/say-as`, and `llm/batch` / `llm/pmap` with `:system`) enable
  provider prompt caching by default; single-shot calls keep it off by default
  so one-off Anthropic requests do not pay cache-write surcharges unless opted
  in via `:prompt-cache #t` or `:prompt-cache {:ttl "1h"}`. Anthropic attaches
  up to 4 `cache_control` breakpoints; official OpenAI, Azure OpenAI, Mistral,
  and Moonshot send a 64-char `prompt_cache_key`; xAI sends `x-grok-conv-id`;
  Ollama accepts `:keep-alive` (duration string or integer seconds). Usage
  tracking (`llm/last-usage`, `llm/session-usage`, `agent/run` `:usage`, and
  `llm/with-budget`) now prices `:cache-read-tokens` and
  `:cache-creation-tokens` using the catalog's cache rates, handling Anthropic's
  additive `input_tokens` and OpenAI/Gemini/Groq/xAI/Mistral/Moonshot/DeepSeek's
  inclusive `prompt_tokens`. Streaming HTTP requests now use a `30s` connect
  timeout and a `120s` per-chunk idle read timeout instead of no read timeout.

### Fixes

- Cassette lookup retains a legacy `max_tokens: 4096` fallback key so existing
  cassettes recorded before `2.2.0` continue to replay without re-recording
  (#207).
- Compaction skips no-op cuts over an existing checkpoint summary, escalates to
  full-history compaction when a single oversized tool turn leaves history above
  the window, and reserves budget for the opening user message during flat-text
  compaction (#210).

## 2.1.0

### Features

- `agent/run` accepts an optional `:authorize-tool-call` callback (#190, #192).
  Before, applications using `agent/run` had no way to ask a user to approve or
  deny a tool call before the handler ran (`:on-tool-call` only observes, and
  its return value and errors are ignored), and event maps lacked the provider
  call ID needed to distinguish identical calls. The callback runs after
  argument validation and policy checks, receives `{:tool-call-id :tool :args}`
  (with defaults filled in), and runs the handler only when it returns `:allow`.
  `:deny`, any other return value, or a callback error returns a generic denial
  tool result without leaking callback error text into model history. Both the
  blocking and cooperative tool loops support it (in the cooperative loop the
  callback can wait on a channel and respects cancellation). `:on-tool-call`
  start and end events now include `:tool-call-id`.

### Fixes

- Cassettes now record and replay the full MCP client lifecycle (`mcp/connect`,
  `mcp/tools`, `mcp/tools->sema`, `mcp/call`, `mcp/close`) and workflow `:mcp`
  resolution offline without credentials (#203, #204). Before, tapes stored only
  `mcp-call` entries, so replaying an MCP script still opened a socket or
  spawned a subprocess and failed without a reachable server and a valid token.
  Cassettes now write additive `v: 1` `mcp-connect` (`initialize` result) and
  `mcp-tools` (`tools/list` array) entries keyed by a SHA-256 hash of the
  credential-free server identity (`:headers` and `:env` are excluded and never
  written to disk). In `:replay` mode, `mcp/connect` opens a replay-only handle
  that never touches the network or OAuth token stores; in `:auto` mode, a
  recorded `mcp/connect` stays offline while calls hit the tape and connects
  lazily if a later unrecorded `mcp/tools` or `mcp/call` must record.
- `sema notebook run` and `sema notebook serve` now register MCP client
  builtins (`mcp/connect`, `mcp/tools`, `mcp/tools->sema`, `mcp/call`,
  `mcp/close`) and the workflow MCP resolver, including across kernel resets
  (#204). Before, calling `mcp/connect` in a notebook raised
  `Unbound variable: mcp/connect`.
- `sema workflow run`, `sema notebook run`, `sema eval`, and standalone
  embedded binaries now flush any active cassette synchronously before
  `std::process::exit` or `--view`'s loop so `SEMA_LLM_CASSETTE_MODE=record`
  persists tapes on Linux and Windows as well as macOS (#204).
- Strict cassette replay (`:replay` / `SEMA_LLM_CASSETTE_MODE=replay`) now
  rejects `llm/batch` and `llm/pmap` instead of calling live providers, skips
  the response cache lookup during strict replay, falls back to cassette replay
  when no provider is configured for cache key resolution, and warns on stderr
  when `SEMA_LLM_CASSETTE` is ignored in a restricted interpreter (#193).
- Anthropic provider requests now sanitize tool names (such as `notebook/new`)
  through a collision-safe bidirectional `ToolNameMap` (#194). Before,
  Anthropic rejected tool names containing slashes. Outgoing tool definitions
  and `tool_use` blocks use sanitized wire names, and incoming streaming and
  non-streaming `tool_use` blocks decode back to the original tool name.
- `sema mcp --check` and MCP tool discovery now sort user `deftool` entries by
  name instead of returning arbitrary hash-map iteration order, and treat
  `BrokenPipe` (for example when piping `sema mcp --check` to `head`) as a
  clean exit (#195).
- `tools->routes` no longer double-encodes parameter schemas in
  `/tools/<name>/schema` responses (#196). Before, `param_schema` was serialized
  to a JSON string and then JSON-encoded again, returning `parameters` as an
  escaped string instead of a JSON object.
- `sema workflow run` prints the exact `--resume <run-id>` command when a run
  fails or is interrupted, and the workflow viewer concatenates
  `events.resume-*.jsonl` segments so resumed runs update their status and keep
  checkpoints on their phase (#197). The workflow viewer approval card also uses
  a compact decision bar and shows captured tool arguments (#198).
- Promise-driven WASM output (used by the playground and debugger) now preserves
  line boundaries and terminates error lines on stderr (#199). Before, each
  streamed fragment created a separate `.output-line` element in the playground.
- A parked evaluation stopped by an eval deadline now reports the time-budget
  error instead of `evaluation cancelled: HostStop`, matching the VM's own
  deadline check.
- Removed the duplicate `string->number` alias on `string/to-number` in
  `sema-docs` (which shadowed the standalone `string->number` math entry) and
  updated `validate()` to reject aliases that collide with entry names.
- A function sees every `set!` that a closure makes to one of its captured
  locals (#202). Before, the function read an old value after the closure had
  been stored with `mutable-array/push!`, `mutable-array/set!`,
  `mutable-cell/set!` or `context/set`, or had been passed to `for-each`, `map`
  or `async/spawn`, and was then called directly. For example,
  `(let ((x 0) (a (mutable-array/new))) (let ((f (fn () (set! x (+ x 1))))) (mutable-array/push! a f) (f) x))`
  returned 0 instead of 1. The cause was that the closure wrote the new value
  only to the shared cell, and the function read its stack slot. The closure
  now writes both. The same stale read is fixed for a closure that a host
  function calls while an evaluation is running (`invokeGlobal` and
  `invokeCallback` from a browser render callback).

### Performance

- Sema code that a host enters outside a runtime quantum (`invokeGlobal` and
  `invokeCallback` in the browser runtime, `sema_eval::call_value` in Rust) no
  longer walks whole collections on each native call (#201). Before, a loop with
  `mutable-array/push!` or `assoc` took quadratic time there, but not through
  eval. The cause was that the VM searched every argument for closures with
  open upvalue cells before each native call, even when no such cell existed
  and even for arguments that the native neither retains nor calls. The VM now
  skips the search when no frame has an open cell, and otherwise searches only
  the arguments that the native declares with `with_escaping_args`. Standard
  library functions that take no callback declare that they retain nothing. A
  host function without a declaration still has all its arguments searched. The
  VM also no longer visits everything a callback captured on each callback
  call, so `(for-each (fn (x) (mutable-array/push! a x)) xs)` is linear too.

## 2.0.2

### Performance

- `assoc`, `dissoc`, and the other in-place map updates no longer copy the
  whole map on each iteration of a named `let` loop or a self-recursive
  internal `define`. Before, a loop such as
  `(let loop ((i 0) (acc {})) (if (= i n) acc (loop (+ i 1) (assoc acc k i))))`
  took quadratic time: 16,000 inserts took 1.1 s and 200,000 took about 4
  minutes. The cause was that the compiler's last-use analysis (`TakeLocal`)
  skipped every function containing a self-tail-call, so the loop variable
  kept a second reference to the map and the uniqueness check in `assoc`
  always failed. The analysis now covers self-tail-calls, and 16,000 inserts
  take 12 ms. `do` loops and `set!` targets still copy.

## 2.0.1

### Errors

- A direct call to a builtin that the compiler turns into an inline opcode
  (`+`, `-`, `*`, `/`, `<`, `>`, `<=`, `>=`, `mod`, `nth`, `string-ref`,
  `string-length`, and the other intrinsics) returns the same error as
  `(apply f args)`. Before, the direct form lost the function name and the
  argument index (`expected string, got int` instead of
  `string-ref argument 1 expected string, got int`), and for `+` and `nth`
  named different accepted types.
- `(+ 1 "x")` through `apply` hints `use (str a b ...)`, and
  `(contains? [1 2] 0)` hints `use (nth coll i)`, as the direct form did.

### LLM

- A cassette replay is no longer written to the response cache. With an
  ambient cassette (`SEMA_LLM_CASSETTE`, `llm/cassette-load`) inside
  `llm/with-cache`, the host completion path stored replayed responses as if
  a provider had returned them. Only live provider results are cached now,
  on both the host and the runtime path.
- Internal: every completion result carries a `ResponseOrigin` (`Provider`,
  `CacheHit`, `CassetteReplay`). Usage is charged only through
  `billable_usage`, which applies the rule for each origin: a cache hit
  charges zero, a cassette replay charges the recorded usage, a provider
  call charges the usage it reported.
- A cache hit inside an `llm/with-budget` scope that is already over its limit
  returns the cached result. It raised "budget exceeded" before, although a
  cache hit spends nothing.
- `llm/batch` (and `llm/pmap`) price each result as served by the provider
  that ran the batch, on the host and the runtime path. The host path used the
  provider name left by an earlier completion for the first result, and the
  default price for the rest; the runtime path used the default price.
- `llm/embed` on the host path prices the result as served by its provider
  (a replay: the provider on the tape) instead of the provider name left by an
  earlier completion.
- A provider round that reports zero tokens counts in `:calls` of the
  `agent/run` `:usage` map and in the notebook cell usage. It was counted as a
  cache hit before. A workflow leaf that spent nothing still emits no `Budget`
  event.
- A cassette replay that the output policy rejects charges the recorded usage
  on every path. Only the runtime `llm/stream` path charged it before. Sema
  never records a response its own policy rejects, so this applies to tapes
  edited by hand or written by another Sema version.

### Playground

- The WebMCP Origin Trial token for sema.run expired on 2026-11-17, so Chrome
  stopped exposing `document.modelContext` there and no playground tools were
  registered. The token is renewed until 2027-03-30.
- WebMCP tools follow the current Chrome API (through Chrome 160): each tool
  declares a `title`, an `outputSchema` (success or `{ ok: false, error }`),
  and all four `ToolAnnotations` members. `execute` uses the
  `{ signal }` argument. An abort stops a worker-backed `run_editor` or the
  active debugger session and returns `CANCELLED`.

## 2.0.0

See the [migration guide](https://sema-lang.com/docs/migrating-to-2)
for required Rust changes, retrieval defaults, and cassette re-recording.

### Breaking changes

- Rust `EmbedRequest` literals must include `options`; `RerankRequest` literals
  must include `timeout_ms`. `Value` and `SemaError` are neither `Send` nor
  `Sync`; send owned Rust data between threads.
- Synchronous evaluation from a running host callback is rejected, including
  evaluation of another interpreter on the same thread. Use async host
  functions or wait for the current call to settle before evaluating again.
- The implicit Voyage embedding model is `voyage-3` (was `voyage-3-lite`).
  Existing indexes must keep their original model or be rebuilt. Together's
  default reranker is `mixedbread-ai/mxbai-rerank-large-v2`.
- Embedding cassettes use `embed-v2` identities and must be re-recorded.
  Embedding inputs must be strings. Malformed options and retrieval responses
  now return errors instead of being silently coerced or partially discarded.

### Added

- Public MCP embedding through `sema::mcp::McpSession` and `McpWorker`, with
  explicit presets, async host-function dispatch, typed errors, cancellation,
  bounded input/output, configurable server identity, and host callbacks.
  `sema mcp --preset embedded --check` lists the selected tools after loading
  their definitions. Built MCP binaries share the CLI's MCP argument parser.
- Shared embedding presets for OpenRouter, DeepInfra, Azure OpenAI, Cloudflare,
  Alibaba, and self-hosted TEI, including provider-specific option validation
  and batching. Native Ollama embeddings use `/api/embed`.

- Native Nomic hosted text embeddings with task selection, dimensionality,
  long-text options, endpoint overrides, and `NOMIC_API_KEY` detection. The
  public `RerankDialect::Nomic` variant remains available for existing custom
  hosts; the hosted preset supports embeddings only.
- Nomic schema-based mock tests and an opt-in live smoke test.
- `Interpreter::register_async_fn`: register async host functions through the
  public crate. The call runs as prepare (interpreter thread), run (Sema's
  process-wide Tokio pool) and finish (interpreter thread), suspends the calling
  Sema task while the future runs, and maps host errors, cancellation and
  worker failures to distinct, catchable errors. The stdlib async offload path
  now shares its cancel hook and assembler with the new `sema_io::host_async`
  module.
- Typed host functions: `FromValue`/`IntoValue`, `register_fn_typed` and
  `register_async_fn_typed` convert arguments and results, with arity and type
  errors that note the argument position.
- `register_async_fn_cx`: one closure with an `AsyncCx` that returns a value or
  `cx.await_future(..)`, spawns tasks on Sema's pool with `cx.spawn`, and gets a
  `CancellationToken` tied to the calling task.
- `ValueRef`: a public, matchable view of values (`ValueRef::slice(args)`) with
  keyword names comparable to `&str` and `MapRef` over both map kinds.

### Fixed

- Read rational components in complex literals, including `1/2+3i`, `3/4i`,
  and the reader's own printed arithmetic results.
- Keep embedding and reranking configuration separate from chat configuration.
  Validate complete responses and cassette replay, preserve input ordering and
  usage, and reject malformed vectors or reranking indices.
- Honor evaluation deadlines while a root is parked on an external wait.
  MCP handlers run through the cooperative runtime; output hooks are restored
  after dispatch, and later calls do not drive earlier detached tasks under
  their deadlines. Compilation borrows span tables and caches native names
  with invalidation on environment changes.
- Clear interrupted callback frames before reusing a VM, preserving captured
  values and allowing later MCP calls to run after a timeout or step limit.
- MCP file tools enforce sandbox capabilities and paths. Compile and disasm
  use session macros without retaining new compile-time bindings. Notebook
  creation preserves the host's LLM state. The CLI build hook runs in process
  and requires an unrestricted session; library adapters and built MCP
  binaries omit build unless the host installs a hook.

### MCP compatibility

- Per-call `timeout_ms` can shorten a session limit. Zero retains the default;
  larger values are clamped. The CLI's `--timeout-ms 0` disables its default.
- Hidden deftools and reserved MCP names cannot be called as user tools.
  Unknown or unavailable names in explicit tool filters are option errors.
- MCP protocol types are non-exhaustive; construct them with their methods and
  include a wildcard arm when matching `ToolContent`.
- MCP sessions bound input frames/source files to 16 MiB and output text to
  1 MiB by default. Collection results retain JSON text, with a depth limit of
  128. Rust hosts can configure the byte limits.

## 1.37.0

Stable release of the editor and runtime update validated in RC1 and RC2.
The release candidate notes below contain the full change list.

### Editor tooling

- Expand LSP completion, signature help, rename, formatting, and diagnostics.
- Add DAP source breakpoints, stepping, scopes, variable inspection, and evaluation.
- Align editor highlighting and indentation with the reader and body macros.

### Runtime and distribution

- Correct reader token boundaries, async dependency handling, MCP cancellation,
  and agent memory preservation.
- Update the ChaCha RNG dependency to fix an SSE4.1 instruction in its SSE2 backend.
- Statically link liblzma and validate signed, notarized macOS distributions.
- Publish stable crates, npm packages, platform archives, and the MCP bundle.

## 1.37.0-rc.2

Second release candidate for 1.37. Not recommended for production use.

### Fixed

- Shell concurrency tests use a child-process barrier to prove overlap instead
  of a two-second wall-clock limit that can fail on busy Windows runners.

- Update `chacha20` to 0.10.2. Its RNG implementation no longer uses an SSE4.1
  instruction in the SSE2 backend, which could crash on older x86 CPUs.
- Editor highlighting recognizes `#true` and `#false`, classifies terminal
  body macros and `parameterize` as keywords, and no longer recognizes
  unsupported block comments or the unbound `eqv?` operator.
- MCP cancellation tests wait for a complete peer outcome instead of racing
  the fixture's marker write. Invalid PID markers and failed process probes
  cannot count as successful cancellation.

## 1.37.0-rc.1

Release candidate for the editor and runtime update. Not recommended for
production use until the cross-platform release gates pass.

### Editor tooling

- Expanded LSP completion, signature help, rename, formatting, and diagnostics.
- DAP source breakpoints, stepping, scopes, variable inspection, and evaluation.

### Release stabilization

- Statically link liblzma in release binaries to avoid loading unsigned Homebrew
  libraries on macOS (also prepared for 1.36.1).
- Validate signed macOS thin and universal binaries before distribution.
- Restore browser breakpoint registration and prompt reentrant debugger Stop.
- Preserve cross-evaluation promise and channel dependencies while detecting
  deadlocks. Outstanding background work may still resolve a foreground wait.
- Close MCP handles when a workflow is cancelled during connection setup.
- Preserve agent memory when cancellation discards an active tool call.
- Fix Windows compilation of the runtime watchdog tests.
- Publish prerelease npm packages under `next`, preserving `latest`, and keep
  prereleases out of the stable MCP registry.
- Pin the shared CI toolchain to Rust 1.98.0 for reproducible lint checks.


### Fixed

- Isolate async fuzz fixtures and use native Windows paths in editor tests.

- **Reader: `#true`/`#false` lexed as `#t`/`#f` plus a stray symbol** (`Unbound
  variable: rue`). Both long forms now read as booleans, and `#tx` is a reader
  error.
- **Reader: an explicit `+` sign was not accepted on number literals.** `+42`
  and `+1.5` read as numbers; `(string->number "+5")` returns `5` and
  `(string/number? "+5")` agrees.
- **Reader: a number glued to letters lexed as two tokens.** `1.5e` evaluated
  to Euler's `e`, and `1abc`, `0x1F`, `1_000`, `1.` split into a number and a
  symbol. A number must now end at a delimiter; these are reader errors
  (`invalid number literal`) with a hint pointing at `#x`/`#b` prefixes.
- **Reader: a malformed dotted list under a quote was reported as "quote
  requires an expression after it".** The inner error is reported instead.
- **`set!` on an unbound global silently defined it.** It now raises
  `:unbound` (with a did-you-mean suggestion), as the doc entry always said.
- **`throw` of a string put the write form (with quotes) in `:message`.**
  `(throw "x")` now gives `:message "x"`; `:value` keeps the original for every
  thrown value.
- **Eager bulk constructors aborted the process on an absurd size**
  (limitation #35). `range`, `iota`, `list/repeat`/`make-list`, `list/times`,
  and `string/repeat` raise a catchable error above 100M elements.
- **Malformed `let`/`let*`/`letrec`/named-`let`/`do` forms had no source
  location in their error.** The macro expander rebuilt the bindings list and
  lost the span-map identity; the rebuilt list is now kept when nothing changed.
- **`(:key m)` with two arguments reported `a expects 1 argument`.** The
  keyword-call arity error names the keyword (`:a`), and a second argument is
  now the default for a missing key: `(:b m 0)`.
- `json/decode` returned `nil` for a float outside the `f64` range (`1e400`);
  it now decodes as `inf`.
- `char-upcase`/`char-downcase` truncated a multi-char mapping (`#\ß` → `#\S`);
  the char is returned unchanged, per R7RS.
- `string/pad-left`/`string/pad-right` hints named a nonexistent `string/pad`.
- `sqlite/*` could panic on a non-UTF-8 column alias in user SQL.
- `sema fmt <dir>` failed with "Is a directory"; a directory argument now
  formats every `.sema` file under it.

### Changed

- **Float display uses exponent form beyond the JavaScript thresholds.**
  A float with magnitude `>= 1e21` or `< 1e-7` prints as `1e300` / `1e-8`
  instead of hundreds of digits; every printed form reads back to the same
  value. `number->string` and `str` follow.

- `list/sum`, `apply +`/`*`/`-`, and unary `-` rejected rationals and complex
  numbers ("expected number, got rational"); the shared arithmetic fold now
  promotes them like bignums.

### Refactoring

- Shared `sema_core::{ArgsExt, OptionsExt, ResultExt}` helpers replace
  ~500 hand-written argument type checks, option-map lookups, and error
  mappings; every migrated type error now names the function and argument.
- `value_to_json_schema` is one implementation in `sema-core`. The
  `sema-llm` copy emitted Sema type names (`"list"`) that providers reject
  and the MCP copy lacked `:default` handling; the merged version has both.
- `sema-llm/src/builtins.rs` (15k lines) is split into 22 modules under
  `builtins/`; the CLI's `main.rs` (6.2k lines) into nine modules. Public
  APIs are unchanged.
- Provider HTTP status handling is one `check_status`; the six
  embeddings/Ollama call sites that turned a 429 into a non-retryable error
  now get the normal retry loop.
- `sema pkg search` no longer drops the registry's error body.
- 28 higher-order stdlib functions derive their host-only arm from the
  runtime arm instead of carrying a hand-written copy.

### Paths and atomic file writes

- New `sema_core::path` (`PathExt::{absolute_from, resolve_allow_missing,
  is_same_destination_as}`, `PathBoundary`) and `sema_core::fs::AtomicFile`
  (`write`, `write_through`, `write_private`) replace four hand-rolled
  temp-file writers and the lexical fallback in sandbox containment checks.
  `--allowed-paths` and `path/within?` now fail closed when a path cannot be
  resolved; `sema build` refuses an output path that resolves to the source
  file through a symlink, hard link, or `..`; `sema fmt`, `sema pkg`, notebook
  saves, `kv/flush`, `patch/apply-file`, build outputs, the dev server's
  `app.vfs`, the LLM cache, MCP token stores, and workflow evidence bundles are
  written atomically (temp file, fsync, rename). Editors write through a
  symlink instead of replacing it.
- **`sema build --target web app.sema -o app.sema` overwrote the source with
  its own archive.** The web target now runs the same source-collision
  pre-flight as the native targets.

### sema-web and `sema web`

- **A Sema error inside a `ws/listen` handler was lost** (it escaped into
  browser event dispatch), and a throwing `:on-close` leaked the socket. All
  handlers now route to `onerror`; cleanup always runs.
- **A WebSocket opened inside a component now closes when the component
  unmounts**, like `http/event-source` streams.
- **Every `store/*` function tolerates blocked storage** (private mode,
  sandboxed iframes): the error goes to `onerror` and a fallback is returned,
  as `store.md` always said. Previously only `get`/`set!` were guarded.
- `http/event-source`: a throw from the SSE pump's cleanup is reported instead
  of becoming an unhandled rejection.
- `sema web`: an `import` that does not exist is a build error shown in the
  page (was a runtime "operation not supported on this platform"); build-error
  text is HTML-escaped; the LLM proxy validates request bodies (`400`) and
  warns at startup when bound to a non-loopback host; the auto-open URL is
  correct for IPv6 hosts.
- `http/serve`: a handler that raises now logs the cause to stderr (the
  response stays the bounded 500).
- Examples: `examples/web/README.md` explains how to run the browser examples;
  `counter.sema` persists its count; `examples/web-demo/chat.sema` is back in
  sync with the e2e fixture (a test now pins that); `sema-web-app` no longer
  tells users to run `make`.
- Docs: the Todo and Streaming Chat samples used a nonexistent `string=?`;
  many smaller corrections across `website/docs/web` (see
  `docs/bugs/2026-07-28-sema-web-adversarial-findings.md`, findings 38–53).

### Documentation

- The builtin doc-example checker
  (`crates/sema/tests/suites/doc_examples_test.rs`) now runs in CI: it handles
  multi-line forms, strips trailing comments from expected values, treats an
  evaluation error as a failure, and accepts `; => error: ...` expectations.
  996 examples are verified; the entries it flagged were corrected.
- Twenty thin builtin entries were rewritten with full explanations, edge
  cases, and verified examples: `reverse`, `last`, `make-list`, `zip`, `assq`,
  `list/interleave`, `list/take-while`, `list/drop-while`, `list/sum`,
  `list/shuffle`, `string/to-list`, `path/absolute`, `sys/args`,
  `sys/elapsed`, `http/html`, `http/redirect`, `http/not-found`,
  `stream/write`, `prompt/template`, `text/split-sentences`.
- Builtin entries gained `params`, `returns`, and `see_also` metadata across
  the stdlib (LSP signature help, `sema doc`, and MCP `docs_search` use them),
  and the stub entries for `proc/*`, `pty/*`, `fs/*`, `reflect`, `event/*`,
  the `term/*` emitters, and `workflow/approval` now have full descriptions
  and examples.
- Website: `cli.md` documents `sema doc`, `sema update`, `sema web`,
  `sema workflow`, `sema dap`, `--allowed-paths`, the `build`/`fmt`/`pkg`
  flags that were missing, all 14 REPL commands and the `*1`/`*e` history
  variables, and more environment variables. `formatter.md` documents
  `--max-blank-lines`, `max-blank-lines`, and `ignore`. `lsp.md` no longer
  says the VS Code extension lacks LSP support. New `stdlib/pio.md` page;
  eight stdlib pages are now linked from the stdlib index. Language docs
  explain number-literal rules, that `(1 . 2)` is not a pair, `let` vs
  `if-let` binding shapes, that `try` has no `finally`, `reduce`/`partition`/
  `get`/`format` argument conventions, the `regex/replace` argument order, and
  JSON key decoding. `docs/limitations.md` records `do`-loop closure capture
  (#39) and closes #35.

## 1.36.1

### Fixed

- macOS release binaries embed liblzma instead of loading Homebrew libraries
  from the build machine. This fixes launch failures with hardened-runtime
  library validation and on Macs without Homebrew xz (#163). Developer ID
  signing and notarization remain enabled.
- Release validation checks both macOS architectures and the universal MCP
  executable for non-system library dependencies, valid hardened-runtime
  signatures, CLI startup, and MCP initialization before publication.
- Preserve agent memory when cancellation discards an active tool call.

## 1.36.0

### Fixed

- **`sema web` panicked at startup for any app that uses `import`.**
  `__web/prepare` built the multi-file `.vfs` archive on the VM thread, and the
  build constructs fresh interpreters whose prelude load is a legacy VM entry —
  rejected inside the dev server's runtime quantum ("legacy native callback
  cannot re-enter a VM during an active runtime quantum"). The build now runs
  as a quarantined blocking job on the runtime's executor, off the VM thread;
  the `{:mode ...}` result (including build errors, which still reach the error
  overlay) resumes the parked frame. Single-file apps were unaffected.

- **`deftool` `:default` was silently ignored (#85).** The JSON Schema sent to
  the LLM never carried it, and a missing argument reached the handler as nil.
  `:default` is now emitted into the schema, the field is excluded from
  `required` (so `:optional #t` is no longer needed alongside it), and the
  default value is injected at call time in both `tool/invoke` and the agent
  loop.
- **`take`/`drop` with swapped arguments now say so (#84).** A collection in
  the count slot produced a bare "expected int, got list"; it now gets a hint
  naming the likely argument swap, matching what `nth` already does.
- **`file/fold-lines*` per-line limit is independent of chunk sizing.** The
  1 MB documented per-line bound was the same constant as the per-chunk batch
  budget, so raising the batch caps would have silently raised the line limit
  too. The bounds are now separate; legal near-limit lines split across
  chunks instead of being rejected.

### Added

- **`sema pkg --json`.** Every package command accepts `--json` (before or
  after the subcommand) and writes one JSON document to stdout with status
  messages omitted, so scripts can parse the result directly.
- **`string/index-of` start offset (#83).** Optional third argument: the
  character index to start searching from, enabling find-next loops. The
  returned index stays relative to the whole string; 2-arg calls are
  unchanged.
- **`sema pkg whoami`.** Shows which registry account the stored token belongs
  to (username, email, official/admin flags, registry URL) via the registry's
  `GET /api/v1/me`. A registry without that endpoint reports "registry too
  old"; a revoked token and a missing login each get a distinct error.
- **`sema pkg login --username`.** Logs in with a registry username and
  password (`--password`, or an interactive prompt) and exchanges them for a
  freshly minted API token, which is stored exactly as `--token` would be.

### Performance

- **Faster line-fold pipelines.** `file/fold-lines*` chunks now carry up to
  16384 lines / 4 MB (was 2048 / 1 MB), cutting chunk-boundary round-trips
  about 8× on 1BRC-shaped input, and `dispatch_native` skips reinstalling the
  task context when the installed one is already correct (a pointer compare
  instead of per-native-call Rc/RefCell churn).

## 1.35.0

### Added

- **Notebook LLM cost tracking (#68).** Cost visibility is now ambient instead
  of a `(llm/session-usage)` cell you remember to add. Every cell eval runs in
  a per-leaf usage scope (the same mechanism workflow leaves use, so spend from
  async tasks and agents started in a cell is attributed to that cell), and the
  cell's output records `cost_usd` plus a `usage` object (prompt/completion/
  total tokens, cache tokens) mirroring the `(llm/session-usage)` shape. The UI
  shows a per-cell badge (`$0.0123 · 1,234 tok`, prompt/completion split on
  hover) and a session-cumulative `session $…` total in the status bar; reset
  zeroes it. A re-run served from `llm/with-cache` visibly costs `$0.0000`
  (`LeafUsage` gained a `cache_hits` counter to tell "cached" from "no LLM
  call"), while unpriced models stay unmarked. Headless `sema notebook run`
  prints per-cell cost lines and a final `session cost:` summary. The
  `.sema-nb` `usage` field is optional, so existing notebooks are unaffected.

- **`proc/run` runs a child on the parent's terminal (#95).** There was no way
  to hand the terminal to an interactive program: `shell` captures stdout and
  stderr into pipes, `proc/spawn` streams them into buffers you poll, and
  `pty/spawn` gives the child a *new* pty, so a terminal app could not shell out
  to `$EDITOR` or a pager. `(proc/run ["nvim" path])` blocks until the child
  exits and returns its exit code; the child inherits stdin, stdout, and stderr
  unchanged and stays in the parent's foreground process group, which it must to
  read the keyboard. It takes the same `{:cwd … :env {…}}` options map as
  `shell` and `proc/spawn`, and needs the `process` capability. Called from
  inside `io/with-raw-mode` it hands the child a terminal in cooked mode and
  restores raw mode when the child exits. It blocks the whole VM for the child's
  lifetime, by design — the child owns the screen and the keyboard, so no
  sibling task may run and write to either — and for that reason it refuses to
  run when stdin is not a terminal, where inheriting the file descriptors would
  corrupt a host's I/O stream (`sema mcp`, a notebook cell) instead.

- **`agent/run` reports its own token/cost tally as `:usage`.** The 3-arg form's
  result map gains `:usage` — `{:prompt-tokens :completion-tokens :total-tokens
  :cache-read-tokens :cache-creation-tokens :model :cost-usd :calls}` — summed
  across every round of the tool loop, on both the blocking and non-blocking
  paths. Before, the only cumulative accessor was the process-global
  `llm/session-usage`, which mixes in every other call and needs diffing to
  attribute one turn. Nested scopes now also merge into their parent on drop,
  so an `agent/run` inside a `workflow/step` no longer blinds the step's own
  usage attribution.

- **`agent/run` can hand back the transcript of a cancelled run (#87).** A run
  stopped with `async/cancel` has no return value — `async/await` raises — so
  the conversation it had assembled was lost, and the next turn resumed from
  stale state. The new `:on-partial` option receives the same
  `{:response :messages :session}` map the run would have returned, including
  the correlated `assistant(tool_calls)` / `tool_result` rounds, just before the
  cancellation propagates. It also fires when a run ends with an error. The
  callback runs in the cancelled task's last step, which cannot park again, so
  it must only capture the value, never suspend. The text of a round still
  streaming when the cancel lands is delivered through `:on-text` only. A run
  with `:memory` already wrote its partial turns back to the thread; that thread
  is text-only, so `:on-partial` is the route for the correlated `:messages`.
  An `:on-partial` callback that itself raises is ignored, so it can never
  replace the run's original error (a timeout or cancellation surfaces as
  itself, not as the callback's failure).

### Removed

- **The async-runtime migration inventory gate.** `runtime-match-map.tsv` was a
  file:line snapshot of every production match from the unified-runtime
  discovery scan, and `scripts/check-unified-runtime-inventory.sh` failed CI
  whenever a fresh scan differed from it. The migration is finished and every
  ledger row is terminal, so the snapshot no longer detected migration work — it
  detected line numbers moving, and any unrelated edit above a recorded line
  broke the build (the `sema mcp` timeout fix in #153 did exactly that). The
  snapshot, the checker, and the five tests that drove it are deleted. The live
  guard is unchanged: `scripts/check-unified-runtime-legacy.sh`, driven by
  `runtime_conformance_test`, still forbids *new* blocking and legacy call
  sites, and needs no snapshot to do it.
  `docs/internals/async-runtime-inventory.md` stays as the historical record.

### Fixed

- **`sema mcp` no longer wedges permanently on a runaway `eval` (#153).** The
  server's stdio loop is single-threaded and serial, so a call that ran
  forever (an infinite loop, no I/O) spun the process at 100% CPU and left
  every later request unread on stdin — the only recovery was killing the
  process. `eval`, `run_file`, and user-defined `deftool` handlers now run
  under the same wall-clock deadline mechanism `sema run --timeout` and
  notebook cells already use: a runaway call now returns a normal
  `evaluation exceeded time budget` tool error and the server keeps serving
  requests. Configure the default with `sema mcp --timeout-ms <MS>` or
  `SEMA_MCP_EVAL_TIMEOUT_MS` (default 300000ms / 5 minutes; `0` disables —
  not recommended). A caller can also override it per call with a
  `timeout_ms` argument on `eval`/`run_file`. `timeout_ms` must be a
  non-negative integer; negative, fractional, and string values return a tool
  error instead of silently using the server default. The deadline is checked
  at VM loop back-edges, so it bounds runaway Sema loops but cannot interrupt
  a native handler mid-operation.

- **Cross-module `import`/`load` no longer unbinds unrelated globals (#152).**
  Two compounding VM bugs: inline-cache slot offsets were numbered per compiled
  unit, so functions from two unrelated units could collide on the same
  physical cache slot; and a stale `base_globals` snapshot could drop a script
  global defined between module compilations. Cache offsets now come from one
  process-wide counter, and the snapshot is taken correctly — a script that
  imports a `load`-calling module and later calls another module through an
  I/O builtin no longer hits `Unbound variable` on its own globals.

- **LSP: definitions and imports nested inside `(module …)` forms are found by
  every scanner.** Goto-definition, hover/completion docs, the outline,
  workspace symbol search, call hierarchy, document links, and semantic-token
  classification all scanned only true top-level forms and went blind inside a
  module wrapper; they now share one module-flattening pass.

- **LSP: inlay-hint argument positions come from the real tokenizer.** The
  char-by-char scan mis-classified char literals (`#\(`), f-strings, regex
  literals, quote prefixes (`'a` counted as two arguments), and `#(…)` short
  lambdas (which truncated the position list) — parameter-name hints landed on
  the wrong arguments. Positions are now derived from `sema-reader`'s lexer,
  falling back to the lenient scan on mid-edit lexer errors.

- **`sema fmt --align` groups consecutive one-liner `define`s inside `(module
  …)` bodies**, not just at true top level.

- **`sema eval --json` includes stdin read errors in the envelope.** Reading
  code from a failing stdin reported `"error": null`; the envelope now carries
  the actual cause.

- **`(- -0.0 …)` and `(+ -0.0)` keep the signed zero.** The shared numeric fold
  seeded its accumulator through the additive identity, and `0.0 + -0.0` is
  `+0.0` under IEEE 754; the first operand now seeds by direct assignment.

- **Regex literals (`#"…"`) are scoped as regex by the playground and website
  highlighters** instead of leaking into the surrounding form's scope.

- **Notebook: the toolbar title input sizes to its content** (`field-sizing:
  content`) instead of truncating long titles; browsers without support keep
  the previous fixed width.

### Changed

- **Vendored LLM pricing snapshot refreshed** (2026-07-17 → 2026-08-18, 6319
  prices from models.dev).

## 1.34.2

### Fixed

- **macOS Apple Silicon binaries are signed and published again.** The
  `aarch64-apple-darwin` build failed importing the Developer ID certificate
  with `MAC verification failed during PKCS12 import`. The credentials are
  correct — the same secrets import in the Intel job. dist assigned that target
  to a `macos-14-arm64` runner, and macOS 14's `security import` cannot verify
  a PKCS#12 MAC that uses SHA-256 (the OpenSSL 3 export default). The target is
  now pinned to `macos-15`. One failed target skips the release's `host` and
  `announce` jobs, so 1.34.1 produced no GitHub release, archives, installer,
  or Homebrew formula either.

**1.34.0, 1.34.1, and 1.34.2 are the same library and CLI.** 1.34.0 and 1.34.1
reached crates.io and npm but shipped no binaries; install 1.34.2 for the
archives, the shell/PowerShell installer, and Homebrew.

## 1.34.1

### Fixed

- **Release binaries and installers are built again.** The cargo-dist `plan`
  job compares `.github/workflows/release.yml` against what `dist` generates
  and fails when they differ. The macOS signing change edited
  `.github/build-setup.yml` without re-running `dist generate`, leaving the
  codesign step and the web-runtime gate in opposite orders in the two files,
  so 1.34.0's release workflow stopped before building anything. 1.34.0 is on
  crates.io and npm but has no archives, shell/PowerShell installer, or
  Homebrew formula — use 1.34.1 for those. No library or CLI behaviour differs
  between the two.

## 1.34.0

### Added

- **Workflow policies — `defpolicy` (#50).** A policy is a compiled, immutable
  map that guards a workflow at its boundaries: `:models` (which
  provider/model a call may use), `:tools` (per-tool argument constraints over
  paths, domains, and commands), `:subjects` (semantic allow/deny rules for the
  file, network, command, and external-action a tool actually performs),
  `:input` and `:output` (content scanning, with `:redact` and `:block`
  actions). Install one with `:policy` in a `defworkflow` or `step` meta map.
  Layers compose: any layer may deny, a later layer can only tighten an earlier
  one, and the strictest action wins. Every decision is journaled to the run
  directory as evidence. `policy/without` is a lexical, audited bypass that
  emits a `policy.bypassed` event and never widens the workflow's `:permissions`
  sandbox. `sema workflow check` rejects a source file whose policy or approval
  use is malformed before the run starts.
- **Durable human approval gates — `approval` (#50).** `(approval :key {…})`
  stops a workflow before a sensitive action until a human records a decision.
  In `auto` mode on a terminal it prompts; with an approval authority it writes
  a request sidecar, exits 3, and waits. A separate trusted process decides with
  `sema workflow approve` / `sema workflow reject`, signing with an Ed25519 key
  that is never passed to the workflow process; `sema workflow run --resume`
  then applies it. Decisions are bound to the run, workflow, code version,
  arguments, phase, key, occurrence, and subject digest, so a decision cannot be
  replayed onto a different gate or run. `sema workflow approvals` lists pending
  requests as text or JSON, and the loopback `sema workflow view` viewer can
  record the same signed decision. `sema workflow approval-keygen` creates the
  authority.
- **`sema_version_req` in `sema.toml`** — a package can declare the Sema
  versions it supports, and `sema pkg` refuses an incompatible install with the
  requirement in the error.

- **macOS release binaries are now Developer-ID signed, notarized, and
  Sigstore-attested (#109, #107, #133).** Every `*-apple-darwin.tar.xz`
  carries a hardened-runtime signature and a GitHub Artifact Attestation
  (verifiable with `gh attestation verify`); binaries are submitted to Apple's
  notary service after the release is published. Gatekeeper fetches the
  notarization ticket online on first launch — no "unidentified developer"
  dialog. Degrades gracefully without secrets; see `docs/release-signing.md`
  for setup.

### Fixed

- **A policy `:subjects` deny rule now fails closed on an argument it cannot
  evaluate.** A constraint reports the same error for "compared and not
  covered" and "could not be compared", and the deny and allow lists shared
  that predicate, so a subject a deny rule could not read was reported as
  unmatched and then allowed by `:default :allow`. Because a domain selector
  defaults `:schemes` to `["https"]`, a deny rule for `evil.example.com`
  denied `https://` but allowed `http://`; a `:paths` deny rule likewise
  allowed absolute and root-escaping paths. A deny rule now counts an
  un-evaluatable subject as a match and an allow rule counts it as a
  non-match. A subject that *was* compared and is not covered still does not
  match, so a deny rule naming one host does not deny every other host.
- **`sema pkg add` and `sema pkg update` pick the highest compatible version.**
  The registry orders versions by publish time, not by semver, so a patch
  backported after a newer major was served first and selected — `sema pkg
  update` could report `2.0.0 -> 1.0.1` and walk backwards across a major.
- **A prerelease Sema no longer fails every `sema_version_req`.** A
  requirement excludes prereleases unless it names one, so a `1.34.0-rc.1`
  build matched nothing at all — not even `*`. A prerelease Sema is now
  matched as its release version.
- **`sema pkg install` enforces the project's own `sema_version_req`**, which
  it previously read only for `[deps]`. `sema pkg publish` still validates the
  requirement's syntax only, so a package can be published from CI on a
  different Sema than it targets.
- When no published version is compatible, the error now lists what each
  version required instead of only saying none matched.
- The workflow viewer escapes the phase status before rendering it; it was the
  one agent-controlled field that reached the DOM unescaped.

## 1.33.0

### Added

- **`sema mcp list`** — lists every MCP server with cached credentials, one
  line per server with its token status (`token present` / `token expired`).
  Reads only the local credential store (never the network); the keychain
  backend, which has no enumeration API, says so and points at
  `SEMA_MCP_TOKEN_STORE=file` instead of pretending the store is empty.
- **macOS release binaries are now Developer-ID signed, notarized, and
  Sigstore-attested (#109, #107, #133).** Every `*-apple-darwin.tar.xz`
  carries a hardened-runtime signature and a GitHub Artifact Attestation
  (verifiable with `gh attestation verify`); binaries are submitted to Apple's
  notary service after the release is published. Gatekeeper fetches the
  notarization ticket online on first launch — no "unidentified developer"
  dialog. Degrades gracefully without secrets; see `docs/release-signing.md`
  for setup.

### Improved

- De-flaked the concurrent-agent overlap tests: the load-sensitive
  `wall_ms < 700` ceilings are gone, leaving the load-safe
  `io_peak_inflight() >= 2` lower bound as the concurrency oracle.

## 1.32.1

### Fixed

- **Cancelling MCP operations over HTTP now disconnects promptly on Windows.**
  `mcp/close` (and `tools/list`) teardown relied on dropping in-flight request
  futures from a blocking thread, which left the connection's fate to
  internal HTTP-stack wake timing — on Windows the peer could see no
  disconnect for 30+ seconds after the cancel settled. Transport jobs now run
  as tasks on the shared I/O runtime, where cancellation drops the request
  deterministically on both platforms. Verified by the previously
  Windows-gated cancellation test, now running (and passing) on Windows CI.

### Improved

- Windows test suite fully green (7194/7194) with the last gated oracle
  restored; the stdio liveness probe now genuinely checks process state on
  Windows instead of passing vacuously.
- Repo hygiene that protects future releases: `.gitattributes` pins
  `*.sema`/`*.sh` to LF and test fixtures to raw bytes (autocrlf checkouts
  once corrupted fixtures), and the hermetic embedded-docs gate runs nightly.

## 1.32.0

### Windows fixes — `sema build` works, plus three more

- **`sema build` executables finally run on Windows.** Since the feature
  shipped, every built `.exe` booted as the plain sema REPL: the embedded
  payload's PE resource directory was serialized in insertion order, which
  linear parsers read fine but the Win32 `FindResource` binary search (the
  spec requires sorted entries) could never see. The final branding pass now
  re-serializes the tree sorted (editpe 0.2) — payload, icon, and version
  info are all API-visible. Verified end-to-end on Windows CI.
- **Security: tarball extraction rejects rooted driveless entries.** On
  Windows, a tar entry like `/tmp/pwned.txt` isn't "absolute", passed the
  old check, and re-rooted onto the destination drive — writing outside the
  extraction directory.
- **`sema fmt`'s non-glob `[fmt] ignore` entries now match on Windows**
  (separator mismatch made them silently inert).
- **Memory-store flush rollback works on Windows** (append-mode handles
  can't truncate; a failed flush left a torn JSONL line that survived retry).
- The Windows test suite went from 189 failures + 9 hangs to a single known
  test-infra failure (7192/7193); Unix-only suites are cfg-gated and the
  rest of the failures were test portability, fixed. See
  docs/bugs/archive/2026-07-29-windows-product-bugs.md.

### CI overhaul — one gate, fail fast, release-path fixes

- **Push CI drops from ~44 to 8.5 minutes wall clock** (measured steady-state
  on the branch): the advisory Windows leg (0-for-37 green, 44 min/run,
  cold-compiling every time) and the flaky coverage tail moved to a nightly
  schedule; the examples smoke runs as a parallel job (its ~4m release rebuild
  is mtime-bound, not cacheable); superseded pushes cancel in progress;
  docs/website-only pushes skip CI entirely.
- **One gate definition.** ci.yml is a thin caller of verify.yml, and both run
  the same jake recipes (`jake ci` locally = CI). The packaged-crate boundary
  test, web-runtime freshness check, and publish-list guard now run on every
  push instead of only at tag time — the "invisible until release" failure
  mode (16 days red once) is structurally gone. jake's clippy widened to
  `--workspace` to match CI; the shell-hygiene gate (`jake scripts.check`) now
  runs in CI.
- **Release-path fixes:** the MCPB bundle workflow never fired (GITHUB_TOKEN-
  created releases suppress `release:` events — zero runs ever); it now chains
  off the Release workflow. The npm wasm was built outside
  `scripts/wasm-build.sh`, shipping runner paths and missing `opt-level=s` —
  fixed. cargo-dist artifacts (GitHub archives / installer / Homebrew) gain a
  fail-hard web-runtime freshness gate. The two publish workflows merged into
  one (`publish-npm.yml`, name pinned by npm OIDC) so a tag runs verify once,
  not twice.

### Browser runtime (`sema-wasm`) — critical fix

- **Host-invoked Sema calls no longer abort the WASM instance.** A `Vec::pop()`
  passed as an argument to `debug_assert_eq!` in
  `crates/sema-vm/src/restricted.rs` was compiled out of release builds along
  with the macro, so the restricted driver's parked-VM frame index was never
  removed. The next frame lookup resolved a stale index and hit an
  `unreachable!`, surfacing in the browser as `RuntimeError: unreachable`.
  Everything re-entering Sema from a host callback was affected: component
  renders, `on-mount`, `watch` callbacks, and effect bodies. In practice that
  meant `apply`, `update!`, `try`/`catch`, and `map?` were unusable inside any
  Sema Web component.

  It reproduced only in release builds — the native binary never takes this code
  path, and `cargo test` compiles with `debug_assertions` on, so the whole Rust
  suite was green against it. Guarded now by a source assertion plus a new
  workspace-wide `debug_assert_purity` test that rejects side effects in any
  `debug_assert*!` argument.

### Sema Web (`@sema-lang/sema-web`)

Nine of the ten gaps on the framework roadmap, plus the adversarial pass that
followed. The suite went from 297 to 996 unit tests and 47 to 108 browser tests.

- **Composition.** `component/render` renders a child component with props and
  children; `mount!` takes initial props. Each composed child gets its own
  render scope, so its `effect`, `on-unmount`, `local`, and `resource`
  registrations belong to the child instance rather than to the component that
  mounted it. Give repeated children a `:key` **in their props** — the SIP
  `:key` attribute gives the DOM its identity, and the prop gives the child's
  state the same identity.
- **Keyed lists.** `{:key ...}` on a SIP node drives morphdom's node matching,
  so reordering a list preserves each row's DOM node, its focus, and what the
  user has half-typed into it. Duplicate sibling keys are reported in dev mode.
- **Lifecycle.** `(effect deps fn)` runs after render and re-runs when its deps
  change, with cleanup before each re-run and at teardown; `(on-unmount fn)` is
  a direct teardown hook. Both are owned by the component and disposed with it.
- **Async resources.** `resource`, `resource/refresh!`, and `resource/cancel!`
  expose `:loading` / `:value` / `:error`, abort in-flight work on unmount, and
  cannot be overwritten by a stale response.
- **Router.** Query strings parse into `:query`, a not-found route can be
  registered, `router/link` renders an accessible anchor that navigates without
  a page load, and history mode is available alongside the hash default.
  Percent-encoded and non-ASCII route segments now match.
- **Event modifiers and forms.** `.prevent`, `.stop`, `.once`, `.capture`, and
  `.self` on `on-*` attributes, plus `dom/event-form-data` and
  checkbox/radio/select helpers. An unrecognised `on-*` event name is now
  reported instead of silently never firing.
- **Diagnostics.** `SemaWeb.create({ onerror })` installs an app-level error
  hook, and `{ dev: true }` records a bounded timeline of errors, renders (with
  durations), route changes, stream lifecycle, and script loads, readable via
  `web.diagnostics`. Off by default and free when off. An opt-in overlay ships
  as a separate chunk.
- **Testing utilities.** `renderSema()` mounts Sema into JSDOM and returns
  helpers to fire events, read signals, and assert cleanup, on its own
  `@sema-lang/sema-web/testing` entry point so it stays out of production
  bundles.
- **LLM proxy hardening.** Proxy headers are built once for both the streaming
  and non-streaming paths — they previously had opposite precedence, so the same
  config authenticated differently depending on whether the call streamed. The
  stream protocol latches terminal states (a trailing frame could erase an error
  the UI had already shown) and accepts the OpenAI `[DONE]` sentinel. HTTP
  failures now raise with the endpoint, status, and body.
- **Fixed: `(message :user "…")` in the browser.** `message` is a core special
  form, so the module's own `(define (message ...))` never took effect, and the
  value it produces cannot be JSON-encoded — the documented
  `(llm/chat (list (message :user "Hi")))` failed outright. Messages are now
  normalised before encoding.

Gap 9 (Vite plugin, `npm create` template, CI bundle budgets) is dropped rather
than deferred: packaging work, with nothing in the library depending on it.

### Agent memory (`memory/*`)

- **Persistent conversation threads.** `memory/open`, `memory/append`, and
  `memory/messages` implement the transcript half of the long-documented memory
  module: a thread is an append-only conversation log keyed on
  `(:namespace, :id)`, durable as JSONL under `./.sema/memory/`, reloaded by an
  idempotent `memory/open` in the next process. `memory/messages` snapshots a
  thread into an ordinary conversation value. Built for the unified runtime:
  the open load and the append flush run off the scheduler (a per-thread FIFO
  gate serializes flushes; durability is write-through), reads never block, and
  pre-dispatch byte caps bound every disk job. A flush that fails mid-write
  rolls the sidecar back to its pre-write length, so a retry can never
  duplicate or tear lines. `memory/open`/`memory/append` are `FS_WRITE`-gated,
  and the derived sidecar path is checked against the sandbox's allowed paths
  at open.
- **`agent/run` learns `:memory`.** Pass a handle and the run seeds its
  conversation from the thread and appends the new user/assistant text turns
  back afterwards — including the turns a run cancelled via `async/cancel` had
  already produced, so an interrupted agent session is no longer lost (the
  persistence leg of #87). Tool-protocol traffic is deliberately not recorded;
  a thread re-seeds as an always-valid plain transcript.

### Runtime and LSP fixes

- **A Rust-side spawn with a custom continuation is no longer silently
  dropped.** `RuntimeRequest::Spawn`'s parked-VM fast path inlined
  `async/spawn`'s trivial promise-handle mapping for EVERY caller, discarding
  any custom continuation without invoking it — the trap that once broke
  `http/serve`'s accept-loop re-arm. The fast path is now gated on the
  continuation declaring itself trivial
  (`NativeContinuation::is_trivial_spawn_handle`); anything else routes
  through the general pending-stage path and actually runs. First
  deterministic regression test included; `async/spawn`'s hot path is
  unchanged.
- **The LSP declares `positionEncoding: utf-16`** in its capabilities, with a
  wire-level regression test proving request and response positions count
  UTF-16 code units across astral-plane characters. The Python LSP e2e suite
  (56 tests) now runs in CI on every push instead of only via a local
  `jake test.lsp`.

### Phantom docs purged, and a gate so they stay gone

- **Docs for functions that never existed are removed.** The memory *facts*
  half (`memory/remember`, `memory/recall-fact`) and the whole `for`
  comprehension family (`for`, `for/list`, `for/map`, `for/filter`,
  `for/fold`) were documented — with examples — but implemented nowhere; LSP
  completion and REPL apropos advertised names that threw `Unbound variable`.
  The entries are gone (along with the LSP scope-analyzer special-case and MCP
  doc strings for `for/*`; `for-range` and the `for.md` "no such form" redirect
  entry remain), and the never-emitted `Memory` workflow-journal event variant
  went with them.
- **`jake docs-check` now runs a reverse coverage gate.** The existing gate
  checked every registered builtin is documented; the new one checks every
  documented name is registered, so a phantom entry fails CI instead of
  shipping.

## 1.31.5 — 2026-07-27

Twenty-one fixes from an audit of the stdlib, reader/compiler, LLM layer and
notebook. Three of them abort the process; one loses your work.

### Crashes and hangs

- **A deeply nested cell no longer kills the notebook server.** Evaluating a
  cell nested only ~200 deep aborted the whole process ("fatal runtime error:
  stack overflow"), taking every unsaved cell with it — and saving is explicit,
  so that is real work lost. `MAX_RESOLVE_DEPTH` was already there to prevent
  exactly this, but it is calibrated against a main-thread-sized stack, while
  the notebook engine ran on a default ~2MiB thread: the native stack gave out
  before the guard could report. The engine thread now asks for 16MiB, and the
  same input that used to abort returns a depth error while the server keeps
  serving.
- **`text/trim-indent` no longer aborts on multi-byte indentation.** It measured
  the common indent in bytes and sliced that offset off every line, so one line
  indented with an NBSP or ideographic space — ordinary in text pasted from a
  browser or word processor — landed mid-character and killed the process,
  uncatchable by `try`.
- **A source file ending in `#i`, `#e` or `#d` no longer aborts the reader.**
  It indexed past the end of input. Reachable from anything that reads untrusted
  text: a file, `(read s)`, the LSP, the playground.
- **`range` no longer spins forever.** Its counter wrapped at the i64 boundary
  back into the loop: `(range 9223372036854775800 ... 3)` never returned and
  reached 8.4 GB resident in three seconds.

### Silently wrong results

- **`list/sum` agrees with `+` again.** It kept a private i64 accumulator, so it
  wrapped where `+` promotes to bignum — the same list summed two ways gave two
  different answers — and it rejected bignums outright. Both now share one fold.
- **Nested quasiquote follows R7RS.** `` `(a `(b ,c)) `` substituted `c` instead
  of reproducing the form as data, and `,,x` failed with "Unbound variable:
  unquote". This is what macro-writing macros depend on.
- **Desugarings no longer resolve through rebindable names.** Binding `str`,
  `get`, `append` or `list->vector` silently changed the meaning of f-strings,
  quasiquote splicing and map destructuring — ordinary names a program may bind
  by accident. Your own bindings still work for your own calls.
- **Cached agent turns keep their tool calls.** Inside `llm/with-cache` a
  tool-call round was stored as its (empty) content and replayed as a final
  answer: no tool ran, nothing errored, and the entry persisted to disk for an
  hour — poisoning exactly the "re-run the script cheaply" workflow the feature
  exists for.
- **Anthropic parallel tool calls work.** Results were sent as one message each,
  but Anthropic requires all of them in the single message after the assistant
  turn, so every multi-tool turn 400d — and Claude 4.x emits parallel calls by
  default.
- `string/number?` now agrees with `string->number` (it accepted `"+5"`, which
  the conversion rejects, so the idiomatic guard-then-convert returned a
  boolean); `math/sign` accepts rationals and bignums; `math/round-to` no longer
  truncates its `places` argument through i32; `list/page` no longer overflows
  into page 1; a regex literal ending in `\` no longer swallows its closing
  quote; a string line-continuation no longer shifts every later line number
  (which also misplaced LSP jumps and DAP breakpoints); and `%` inside a map
  literal is now counted by `#(...)`.

### LLM accounting and requests

- `Retry-After` is read from the response instead of a hard-coded 5s, so a
  provider asking for 60s is honored and rate-limited fan-outs no longer re-fire
  in lockstep. A cache hit on a priced model no longer books a phantom $0.00
  call. The cache key covers `max-tokens` and tool schemas. Ollama translates
  `stop_sequences`, `json_mode` and `reasoning_effort` instead of dropping them.
  Per-call `:timeout` applies to streaming. OpenAI streaming no longer
  concatenates the tool name across deltas.

### Tests

- Notebook end-to-end coverage goes from 49 to 94 tests: on-disk durability
  against the `.sema-nb` file, session semantics, API hardening, rendering
  safety, overlapping requests, insertion position and pathological input. Two
  boundaries are now pinned rather than assumed — there is no autosave, and undo
  is single-level — so changing either becomes a deliberate decision.

## 1.31.4 — 2026-07-27

- **Cancelling an MCP operation no longer leaks the server subprocess.** On
  cancellation the worker observed the signal and finished, but handed its live
  `McpConnection` back inside the completion payload — and the runtime had
  already reaped the wait that payload belonged to, so nothing decoded it and
  nothing dropped it. The transport stayed open and, for a stdio server, the
  child process kept running: measured still alive 30 seconds after
  cancellation, while the runtime reported zero live tasks and zero resource
  gates, i.e. a leaked process it believed it had cleaned up. Each worker now
  distinguishes cancellation from failure — previously both arrived as
  `Err("cancelled")`, indistinguishable from a real transport error — and drops
  the connection on the worker thread when cancelled, so teardown no longer
  depends on anyone draining a discarded completion. An operation that merely
  failed still returns its connection to be checked back in. Fixed at all three
  worker sites (`mcp/call`, `mcp/tools`/close, and the terminal close).
- **The MCP cancellation tests assert causality instead of wall-clock timing.**
  They encoded "promptly cancellable" as "the peer reacted within 1 second",
  with the fixture releasing itself after 5 — a claim about the machine rather
  than the code, so a loaded runner failed cancellations that had actually
  worked. That intermittent red was indistinguishable from the leak above, which
  is how the leak survived. The fixture now reports *why* its stall ended and
  its self-release is a 120s leak guard; the tests wait for a terminal outcome
  instead of a deadline. The full suite now passes with no retries.

## 1.31.3 — 2026-07-27

- **Publishing works again — the release gate is green for the first time since
  2026-07-09.** Three separate faults had blocked it, none of them visible
  outside a release because `verify.yml` only ran on a tag push:
  - The packaged-crate smoke ran `cargo package -p sema-lang`, which resolves
    the rewritten `sema-core = "=X.Y.Z"` pins against crates.io — but it runs
    *before* publishing, so the version being released is never there yet. It
    could only pass for an already-published version, which deadlocked
    releases: the gate blocked the publish, so the version never landed, so the
    gate kept failing. Packaging the whole workspace in one invocation lets
    cargo satisfy those pins from the siblings alongside it.
  - Hidden behind that: `sema build`'s Windows icon was embedded with
    `include_bytes!("../../../assets/...")`, reaching outside the crate.
    `cargo package` ships only files under the package root, so **the published
    crate could not build at all**. It has an in-crate copy now, synced from
    canonical by `jake icons-assets` like every other consumer copy.
  - The embedded browser runtime was gated by rebuilding it and demanding
    byte-identity, which no contributor could satisfy: rustc derives crate
    disambiguators from host-dependent inputs, so the same source yields
    different bytes on macOS and a Linux runner. It is now gated on freshness —
    vendoring records a fingerprint of the runtime's inputs and CI recompares —
    which is host-independent and also catches VM-internal changes that leave
    the public API untouched.
- **Shipped WASM no longer embeds build-machine paths.** Every wasm-pack build
  goes through `scripts/wasm-build.sh`, which remaps `CARGO_HOME`, the rustc
  sysroot, and the checkout to fixed roots. The browser runtime previously
  carried 180 absolute paths from whoever built it; it is also slightly smaller.
- `verify.yml` gained a manual trigger, so the release gate can be exercised
  without cutting a release.

## 1.31.2 — 2026-07-27

- **crates.io and npm publishing works again.** The publish gate had been red
  since v1.30.0, so v1.31.0 and v1.31.1 were tagged but never reached either
  registry. `sema-vm`'s dev-dependencies on `sema-eval`/`sema-stdlib` (its
  tests and the `runtime_micro` bench use the full stack) inherited the
  workspace's `=X.Y.Z` pin, putting a cycle in the published manifest —
  crates.io requires every dependency a manifest names, dev ones included, to
  already exist, and neither crate can be published before `sema-vm`. They are
  path-only now, which `cargo package` strips, so the uploaded manifest names
  neither; local builds, tests, and benches are unaffected. The publish-order
  guard skips dev edges for the same reason, and still catches real ordering
  mistakes. The embedded browser runtime under `crates/sema/src/web/assets/`
  was also stale against its sources and has been re-vendored.

## 1.31.1 — 2026-07-27

- **Playground concurrency examples un-hung: a root-filtered drive can no
  longer wedge the runtime's timer wheel.** `worker-pool.sema` ran correctly
  under native `sema` but hung forever in the browser with no error, and once
  a session hit the hang every later program using `async/sleep` hung too.
  Both causes were state that a *root-filtered* drive could never reach —
  wasm32 is the only host that drives with `drive_roots` (native `drive()`
  drains pending work and fires timers regardless of ownership, which masked
  the whole class). Since `fire_timer` defers while anything is ready or
  pending, one unreachable item stalls every timer on the runtime forever.
  Two of them existed: closing a channel with no parked sender or receiver
  staged an empty wake batch that belonged to no task (so no selection could
  drain it — this is the one `worker-pool.sema` tripped, filling a buffered
  queue and closing it before any worker parks); and `fire_timer` itself used
  a runtime-wide gate plus an unfiltered timer pop while the same turn's
  `next_deadline`/`inbox_wakeup_required` were already scoped to the
  selection, so a settled root that left parked detached work behind killed
  every later timer — running `timeout.sema` poisoned every subsequent sleep
  in that worker session. Both halves of `fire_timer` are now selection-scoped
  like the rest of the turn. Parked detached tasks still outlive their root
  exactly as before; native hosts take a byte-identical path. Covered by two
  regression tests that hang for 10s on the old code, plus every concurrency
  example running twice in one browser session against a rebuilt playground.
- **`def`, `defn`, and `progn` are treated as the first-class aliases they
  are.** The REPL's "veteran hint" told users to rewrite `defn` as `defun` and
  `progn` as `begin` — both spellings work — the `; defined <name>` echo was
  skipped for `(defn`/`(def`, and `,help` used one `/` separator to mean both
  "alias" and "unrelated form". The functions tutorial also had the
  relationship backwards, calling `define` a shorthand for `defn`; `define` is
  the general binding form, and its signature form is shorthand for binding a
  `fn`.

## 1.31.0 — 2026-07-26

- **`file/fold-lines(-bytes)` joins the synchronous fast path — the 1BRC
  cross-dialect entry is back within 6% of its pre-async record.** The full
  fifteen-dialect benchmark exposed two more faces of the cooperative-dispatch
  overhead: the in-place callback loop deep-walked the fold accumulator
  against the caller on every line (~10× the VM's own execution time on a 10M
  line fold over a growing station map — 38.5 s where 3.6 s was recorded), and
  once that walk was gated on the caller actually holding open upvalue cells,
  the per-line cooperative `Call` round and then the chunked read handoff
  became the bottlenecks. Drive-level continuation resumes now offer the same
  `SyncHofHost` capability the in-quantum HOFs get, `FileLineContinuation`
  drives each buffered chunk of lines as direct synchronous calls when the
  callback is proven non-suspending, and line chunks grow to 2048 lines/1 MiB
  (per-line fairness on the suspending path is unchanged). A trivial 10M-line
  fold now matches the pre-async engine exactly (958 ms vs 957 ms); the
  optimized 1BRC entry lands at 3.83 s (8th of fifteen, ~1.3× ahead of Janet,
  fastest entry without JIT or native codegen) — see the website's
  lisp-comparison page for the refreshed tables.
- **Browser runtime un-broken: re-entrant host callbacks route through the
  restricted driver.** The synchronous-VM-re-entry-bridge removal migrated the
  debugger and macro expansion onto the restricted driver but missed
  sema-wasm's `invokeGlobal`/`invokeCallback` exports, so a JS callback fired
  from inside a native during an eval — `mount!`'s component render, a
  state-change re-render — died with "legacy native callback cannot re-enter a
  VM during an active runtime quantum", breaking every `@sema-lang/sema-web`
  component scenario at mount. `sema-vm` gains `call_value_restricted` (the
  host-adapter twin of `run_program_restricted` for an already-evaluated
  callable); the wasm exports use it whenever a runtime quantum is active. All
  23 sema-web e2e specs pass again.
- **Terminal input: a parked ESC no longer completes as a lone escape while
  its continuation bytes are buffered.** `io/read-key` consulted the 50 ms
  lone-ESC disambiguation timeout before draining available input, so an
  arrow key split across reads could decode as ESC + `[` + the final byte.
  The time-based completion now fires only after a poll confirms nothing is
  waiting. (Also de-flaked the terminal-query preservation test, which
  additionally raced PTY teardown on macOS.)
- **CI actually runs again**: cargo-nextest is installed before `jake
  docs-check` (which runs the LSP builtin-doc-coverage test through nextest),
  and ripgrep is installed for the unified-runtime conformance scanners —
  both had silently stopped every CI test run since the docs-check recipe
  migrated to nextest. The MCP cancellation tests' liveness probe now treats
  a SIGKILLed-but-unreaped transport child (a zombie awaiting tokio's
  background reap) as interrupted, fixing their Linux-only failures.
- **Non-suspending HOF fast path — the post-flip compute regression is
  recovered (PERF-RESIDUAL-1 resolved; release gate lifted).** The `jake bench`
  compute suite exposed a 3–5× regression the async-focused benchmarks never
  covered (deriv 4.78×, string-pipeline 3.92×, higher-order-fold 3.25× vs the
  pre-unification engine): under the cooperative runtime, every
  `map`/`filter`/`foldl`/`reduce`/`for-each` call round-tripped the drive loop
  and every element paid continuation machinery — overhead that dominates
  cheap callbacks. HOF callbacks whose call graph provably cannot suspend now
  run their element loop synchronously inside the parent quantum on a warm
  pooled scratch VM (`crates/sema-vm/src/hof_sync.rs`): a conservative bytecode
  analysis proves non-suspension (memoized per function, invalidated when a
  global along the resolution chain is rebound), and inert native callbacks
  (`(map string/to-number xs)`, `(foldl + 0 xs)`) qualify with no analysis at
  all. Recovered: deriv 1.18×, string-pipeline 1.12×, higher-order-fold 0.78×
  and flat/nested map micros 0.72–0.75× (all three faster than the
  pre-unification engine); the async benchmark matrix is unregressed.
  Suspending callbacks keep the cooperative path unchanged, quantum budgets
  hold at element granularity, and deep `map`-in-`map` recursion de-opts to a
  flat scheduler-free driver instead of growing the Rust stack. Design and
  measurements: `docs/plans/archive/2026-07-24-hof-nonsuspending-fast-path.md`.
- **Drive-loop wall-clock bound check batched to the 64-iteration clock
  refresh.** The per-iteration `saturating_duration_since` was constant between
  clock refreshes and therefore pure redundancy; moving it into the refresh
  block is behavior-equivalent and trims ~2% and syscall pressure on
  drive-heavy workloads.
- **Unified async runtime — terminal-inventory ledger signed off; conformance
  gate green.** The async-runtime migration inventory
  (`docs/internals/async-runtime-inventory.md`) is now terminal for every
  production-matched row. The 68 already-proven core/eval/VM/executor/stdlib/host
  rows were stamped `MIGRATED` after per-row verification against current code —
  the legacy-symbol purge gate (`check-unified-runtime-legacy.sh --check`), the
  exact off-quantum host-adapter allowlist, and the adversarial verification are
  the evidence — joining the A1–C6 resource/context rows.
  `docs/plans/evidence/unified-cooperative-runtime/runtime-match-map.tsv` was
  regenerated to the 931 current discovery matches (line-shift inherits, the
  B8/B9/B3 split-row remaps `R03→R03A` / `R13→R13A` / `R14→R14B` /
  `R21→R21A`/`R21B`, and hand-classified new payloads), and
  `check-unified-runtime-inventory.sh` now accepts commit-annotated terminal
  statuses (`MIGRATED (B7)`, …) via a terminal-prefix match. All nine
  `runtime_conformance_test` cases pass, including
  `unified_runtime_inventory_mapping_covers_exact_current_matches`.
- **WebSocket waits and event selection use source-driven runtime wakes.**
  Client handshakes and client/server message and close waits are event-driven;
  cancelling a pending receive preserves the installed receiver and connection.
  Timer-only `event/select` parks once until the exact earliest deadline. Stdin
  and process readiness cannot notify the runtime, so their VM-thread checks
  retain structural 5 ms timer probes.
- **Unified runtime — `YieldReason::Sleep` (the last TLS yield-signal bridge)
  retired.** `async/sleep`'s structural Timer ABI (`invoke_runtime`) is
  always preferred when a `TaskContext` is installed, so the legacy
  ctx-less value-ABI closure was reached only when a caller bypassed
  `invoke_runtime` entirely: a raw native passed directly to a single-ABI
  (`register_fn`-only) higher-order function like `any`/`every` (not the
  cooperative `register_hof` natives — `map`/`filter`/`sort-by`/… already
  suspend it structurally), or to `apply`, where there is no way to suspend
  anyway. That closure now raises a clear "wrap it in a lambda" error itself
  instead of setting a TLS signal for the VM to relay into
  `VmExecResult::AsyncYield`; outside any runtime quantum (a nested/foreign
  synchronous VM re-entry) it still actually sleeps, unchanged. `YieldReason`,
  `set_yield_signal`/`take_yield_signal`, `VmExecResult::AsyncYield` (and its
  `NativeDispatchResult`/`VmNativeSignal` carriers), and `TaskAction::VmSleep`
  are deleted; `list.rs`'s `check_hof_yield` guard — now redundant, since the
  error surfaces directly from `async/sleep` itself — is deleted too.
  `scripts/check-unified-runtime-legacy.sh`'s zero-tolerance gate is extended
  to guard against reintroducing any of these symbols. See
  `docs/deferred.md`'s LEGACY-SCHEDULER note.
- **Runtime correctness: `cancel_root` now reaps fire-and-forget descendants
  of an already-settled task (CANCEL-ROOT-CASCADE-1).** `Runtime::cancel_root`
  used to cancel only the root's main task and rely on the live
  `cancellation_parent` chain to reach descendants — a detached child spawned
  by a task that had already returned (its spawner removed from
  `state.tasks`) fell off that chain and leaked, running to completion or
  staying parked forever in a persistent host (notebook, embedded
  `Interpreter`, a server cancelling one root while others run). `cancel_root`
  now sweeps every live task by `origin_root` (a field that survives an
  intermediate spawner's removal, unlike `cancellation_parent`), reaping the
  whole subtree regardless of how deep or how settled its spawners are, with
  the same C2 eager wait teardown and exactly-once composition the
  `async/cancel` path already relied on. See `docs/deferred.md`
  §CANCEL-ROOT-CASCADE-1.
- **SRV-1 (concurrent `http/serve`) — RESOLVED, fail-fast guard deleted.**
  `http/serve`'s accept loop no longer blocks the VM thread: it parks
  cooperatively on a re-arming `WaitKind::External` fed by the request
  channel (proven deadlock-free by four focused runtime tests,
  `crates/sema-vm/src/runtime/tests.rs`'s `srv1_spike_*`, at the real
  `Runtime` API level — an idle External keeps the runtime `Idle`, never a
  false `Quiescent`/deadlock; independent parked tasks settle independently;
  a re-arming continuation loops indefinitely with no leak; shutdown while
  parked tears down cleanly), each connection runs as its own spawned task,
  and a server-side WebSocket handler's `(:recv conn)` suspends cooperatively
  too instead of pinning the VM thread with `blocking_recv` — so a slow,
  async-parked, or WebSocket-idling handler no longer blocks its siblings.
  The `in_runtime_quantum() && current_task_id().is_some()` fail-fast guard
  that used to reject `http/serve` inside `async/spawn` is deleted:
  `http/serve` now genuinely composes there. All four acceptance scenarios in
  `crates/sema/tests/http_serve_concurrent_test.rs` are un-ignored and green,
  plus a new synthetic-level cancellation gate
  (`crates/sema/tests/http_serve_cancel_test.rs`) proves an idle WebSocket
  handler's task is reaped (no leak) on cancellation. An uncaught handler
  error now produces a bounded 500 ("Handler did not respond") rather than
  the old serial loop's `{"error": "..."}` JSON body — undocumented either
  way, and now pinned by a dedicated test. See `docs/deferred.md` §SRV-1 for
  the two runtime-adjacent traps this work routed around without a
  `sema-vm` change (`spawn_via_registry`'s `VmResume` fast path silently
  dropping a non-default `Spawn` continuation; a synchronous `call_callback`
  re-entry suspending `in_runtime_quantum()` for its duration), both flagged
  as open follow-ups for the next caller in this area.
- **Unified runtime — Step G callback re-entry (nested `eval` and multimethod
  dispatch):** the last two gaps where a synchronous evaluator re-entry could
  not host a suspension are fixed. `(eval '(async/await (async ...)))` now
  runs the eval'd form under the SAME runtime quantum instead of a fresh,
  scheduler-less VM — `__vm-eval` gained a runtime-ABI path that wraps the
  compiled chunk as a callable (`sema_vm::program_as_callable`) and hands it to
  the runtime as a cooperative `NativeOutcome::Call`, exactly like a
  higher-order-function callback. A direct multimethod call `(mm x)` whose
  SELECTED method suspends (`async/await`, `channel/*`, …) now suspends
  cleanly too, instead of leaking "internal error: runtime native function 'X'
  requires runtime invocation" — the VM's direct-call sites route a
  runtime-quantum multimethod dispatch through the same cooperative Call path.
  Synchronous value-ABI evaluation and multimethod calls outside a runtime
  quantum are unchanged. `apply` now uses the same runtime dispatcher, so a
  selected multimethod method can suspend there as well. See
  `docs/deferred.md`'s Step G entry.
- **WASM Promise-driven roots — the deletion (P6-3 step 5):** the shipped
  HTTP-replay loops (`evalAsync`/`evalVMAsync`/`runEntryAsync` re-running the
  whole program on every host I/O, up to `MAX_REPLAYS=50`) and the playground
  worker's `SharedArrayBuffer`/`Atomics.wait` sleep fallback are deleted. The
  three async entry points are now thin Promise-returning wrappers over the
  `evalPromise` seam — submitted as ONE root, never replayed, with real
  single-execution `http/get`/`async/sleep` support — while keeping their
  existing JS method names and JSON result shape. Playground programs execute
  exactly once — an `http/get` no longer re-runs the program up to 50× — and
  `async/sleep` now drives through `setTimeout` with the page responsive
  instead of a blocking `Atomics.wait`. Evaluations submitted concurrently are
  individually cancellable: Stop routes through
  `RuntimeCommandHandle::cancel_root` and cancels the exact in-flight root, not
  every root in the worker. The playground worker's SharedArrayBuffer/Atomics
  control protocol is removed entirely, and the real-browser acceptance gate
  (`playground/tests/unified-runtime.spec.ts`) is committed as evidence, with
  its transcript at
  `docs/plans/evidence/unified-cooperative-runtime/p63-browser-gate-transcript.txt`.
  The debugger's own HTTP marker flow and the synchronous entry points'
  (`eval`/`evalGlobal`/`evalVM`) interruptible-sleep support are intentionally
  kept (verified live consumers beyond this step's scope) — the two documented
  survivors are the sync-entry-point sleep busy-poll and the
  debugger-narrowed HTTP marker; see `docs/deferred.md`'s P6-3 entry.
- **Public host API (P6-1):** `Interpreter` gains `submit_str`/`submit_value`/
  `drive_until_settled`/`drive_turn`/`take_output`/`command_handle`/`shutdown`,
  with `RootOptions{capture_output}`, root-tagged `OutputEvent`, and
  `RuntimeCommandHandle` — a `Send + Sync` handle for cross-thread cancellation.
  The CLI now cancels gracefully on Ctrl-C (double-press hard-exits, 130); the
  notebook engine drives cells through the API with per-cell output capture,
  in-order stderr, and cross-thread cell cancellation.
- **Runtime fast-path recovery (0b/0c):** HOF compute with substantial
  callbacks and task fan-out beat the pre-unification engine
  (primes/spawn-storm 0.7×) — cheap-callback HOF compute (deriv-class) needed
  the later non-suspending fast path above; channel rendezvous
  7.4×→~1.4× via inline completion + direct task-to-task handoff; O(1)
  cancel-waiting and ready-remaining; depth-bounded value drop; divan scheduler
  micro-benchmarks (`jake bench.micro`).
- **Advisory Windows CI leg:** `ci.yml` gains a `test-windows` job
  (`windows-latest`, `cargo nextest run --workspace`) with
  `continue-on-error: true` — advisory until first green, then promoted to
  required.

### Added

- **Authenticated MCP servers in workflow runs — headless precursor** (per
  `docs/plans/2026-06-24-workflow-mcp-auth.md`, §9 items a–c). A `defworkflow`
  can declare the MCP servers its leaves need in a new `:mcp` meta key
  (alias → the same spec `mcp/connect` accepts, plus `:auth`, a least-privilege
  `:tools` manifest, and a `:persist` store scope); the runtime resolves and
  connects them all **before any phase runs**:
  - Declared aliases are bound in the workflow body as live, connected handles —
    leaves never call `mcp/connect` themselves. Calls to tools outside the
    declared `:tools` manifest fail fast before touching the wire, and agents
    built from the connection only ever see declared tools.
  - A server whose OAuth session can't be satisfied from the token store gates
    the run: it exits `{:status :needs-auth :servers […]}` (CLI exit code 2)
    with per-server `sema mcp login <url>` guidance instead of burning compute.
    Authenticate once, re-run, and the persisted session is reused — and
    refreshed — silently on every later run.
  - Scoped, encrypted token stores via `:persist`: `:keyring` (OS keychain),
    `:workflow` (`.sema/auth/<workflow>/`), `:run`
    (`.sema/runs/<run-id>/auth/`), `:none` (in-memory). File-backed scopes are
    ChaCha20-Poly1305-encrypted at rest with a keyring-held (or
    `SEMA_MCP_AUTH_KEY`) key, written `0600`, and refuse to write a token under
    a directory git would track.
  - The journal gains additive `auth.required` / `auth.granted` / `auth.failed`
    events (alias + scopes + expiry only — never token material), the `:mcp`
    manifest lands in `metadata.json` with header/env values redacted, and
    `sema workflow view` shows a `needs-auth` pill plus a read-only per-server
    auth panel (`GET /api/run/:id/auth`).
  - `sema mcp login` accepts `--token` (and `--expires-in`) to install a
    pre-issued token on headless/CI machines without a browser flow.
  - The dashboard's one-click Connect/Forget write endpoints (plan's §9 item
    (d)) shipped separately — see below.
- **Interactive MCP auth inline on `sema workflow run`**. On a real terminal
  (stdin AND stderr both TTYs, no `CI`, and `--no-auth-prompt` not passed), a
  needs-auth gate now logs in right there — the same browser/loopback flow
  `sema mcp login` runs — instead of exiting 2. Success persists to the
  declared server's `:persist` store (`:none` uses the session for this
  connection only) and continues the run with `auth.granted` `source:
  "consented"`; a declined/failed/timed-out login prints one line and falls
  back to the existing exit-2 guidance. Headless runs, CI, and
  `--no-auth-prompt` are unaffected — byte-for-byte the same exit-2 contract
  as before.
- **Dashboard one-click Connect/Forget for MCP auth** (plan's §9 item (d)).
  `sema workflow view`'s Auth panel gains `POST /api/run/:id/auth/:alias/connect`
  and `.../forget`: `[Connect]` runs the same browser/loopback OAuth flow
  `sema mcp login` does, in the background, and persists the session to the
  declared server's `:persist` store; `[Forget]` deletes it from both the
  scoped and default stores. Every write route requires a random per-process
  session token (`X-Sema-View-Token`, minted at startup and embedded in the
  served page) — missing or wrong is a `403` with no side effects, and the
  custom header alone defeats cross-origin CSRF (no preflight response, ever).
  `GET /api/run/:id/auth` now merges in-memory flow state over the journal-
  derived status, so the panel reflects a pending/just-finished dashboard login
  immediately (`"connecting"`, then `"authorized"`/`"failed"` + reason) without
  waiting on a new run.
- **`shell/quote` and a `shell` `:cwd`/`:env` options map** (#89, PR #100).
  `shell/quote` POSIX-single-quotes a string so it survives interpolation into
  a `sh -c` command line untouched by shell metacharacters (pure
  string→string, ungated like other string helpers; the single-string form of
  `shell` still runs through `cmd /C` on Windows, unaffected). `shell` now
  accepts an optional trailing options map — `{:cwd "path" :env {"KEY"
  "val" ...}}` — to run the command in a working directory and/or with extra
  environment variables; only the *last* argument qualifies, and only when
  it's actually a map, so the positional argv form is unchanged. Honored
  identically on the synchronous and `async/spawn`-offloaded paths, via the
  same `command_opts` helper `proc/spawn` already used.
- **`map-indexed` and `enumerate` builtins** (#90). `(map-indexed f xs)` calls
  `f` with each element's 0-based index and value (`(f i x)`), collecting
  results into a list; `(enumerate xs)` pairs each element with its index as
  `(index element)` lists. Both accept a list or vector and always return a
  list.
- **`string/truncate-width`** (#92) — clamp a string to a target display width,
  the truncation counterpart to `string/width`. Splits on grapheme-cluster
  boundaries so wide glyphs (CJK, emoji) are never cut in half, and takes an
  optional ellipsis string appended within the width budget. TUI cells that
  clip long text (palette descriptions, tool-arg cells) no longer misalign by
  falling back to a codepoint count.
- **`sema update`** — updates sema to the latest (or a specific `--version`)
  released binary in place. Downloads with a byte-progress bar, verifies the
  SHA256 checksum against the same `.sha256` sidecar cargo-dist publishes for
  every release asset, sanity-checks the downloaded binary (`--version`)
  before touching anything live, then atomically swaps the running executable
  via `self_replace` (safe on Windows' locked-exe semantics too). Warns (does
  not block) if the install looks Homebrew/Linuxbrew/Scoop-managed, pointing
  at the package manager's own upgrade command instead. `--check` reports an
  available update without installing it; `-y`/`--yes` skips the prompt.

### Changed

- **`async/sleep` and `async/timeout` accept a float duration**, not just an
  int — a duration is naturally a number, and `(round …)` / `(math/random)` /
  ordinary arithmetic routinely yield floats. A float is rounded to the nearest
  whole millisecond; non-finite or non-number values are still rejected.
- **`examples/async-everything.sema`** is a comprehensive async regression
  canary: it exercises every async-offloaded native family (files, streams,
  archives, pdf, sqlite, kv, subprocess, pty, git, cpu scans, opt-in http+llm)
  under deep nesting with upvalue-capturing callbacks that cross nesting levels,
  driven by 3 concurrent loops using distinct async strategies (`async/all`,
  `spawn`+`await`, `race`), with a live heartbeat proving the VM thread never
  stalls. Loop it with `SEMA_ASYNC_EVERYTHING_LOOPS=N`.
- **`examples/sema-coder` moved to its own repo** (like the editor plugins) —
  the in-repo copy is removed.
- **The game-of-life example is a full TUI** — altscreen rendering with mouse
  support, built on the raw-mode/altscreen/mouse guard macros.
- **Unified cooperative runtime.** All async — language promises/channels,
  external I/O, timers, resource acquisition, and the debugger — now runs on a
  single interpreter-owned cooperative scheduler through one structural native
  ABI; the previous split scheduler and its thread-local suspension bridges are
  gone. User-visible effects:
  - **`(async/run)` is a transitive settle-barrier**, not a ready-drain: it now
    waits for every transitively-spawned descendant that is parked on a
    self-resolving wait (a real `async/sleep` timer or an in-flight external I/O
    job) to finish before returning, instead of returning as soon as the ready
    queue drains. It still does not deadlock on cycle-forming waits (a promise,
    channel, or resource slot another task holds), so a rendezvous-blocked or
    self-awaiting child releases the barrier rather than hanging it.
  - **`apply`, `call-with-values`, and multi-list `map`** now compose with
    async/channel operations — e.g. `(apply async/spawn …)`,
    `(call-with-values … async/resolved)`, `(map channel/send …)` — instead of
    raising an internal "requires runtime invocation" error.

### Performance

- **Perf wave 3 — call dispatch** (cumulative, plain-release M2 Max: tak −3.7%,
  1BRC-optimized −3.5% on 1M rows / −5.8% on 10M, 1BRC-simple −3.6%; nqueens
  and deriv unchanged):
  - **Decoded-callee inline cache.** `CALL_GLOBAL` cache slots store the callee
    pre-decoded (`Plain` / `VmClosure` / `Native`), resolved once on miss — a
    hit dispatches with no `Value` clone and no downcast. Cache geometry and
    `(spur, env-version)` invalidation are unchanged.
  - **Native calls stay in the dispatch loop.** A successful, non-yielding
    native call no longer exits and re-enters the interpreter loop (each exit
    paid an interrupt check plus a full frame/code/pc reload); exceptions,
    async yields, and debug hooks still take the re-entry path.

### Fixed

- **Many more blocking natives are now scheduler-compatible under `async`.** A
  native that ran a blocking syscall on the cooperative VM thread would freeze
  every concurrent task; the offload pass (PR #119) is now extended to the
  stragglers: `io/read-key` (was an untimed blocking stdin read), the serial
  port ops (`serial/read-line`/`send`/`write`/`open`), `proc/write-stdin`,
  `proc/close`, `pty/write`, `pty/close`, `stream/read-all`/`read-byte`/
  `write-string`/`write-byte`, `gzip/compress`/`decompress`, the `secret`/`pii`
  scanners, `term/spinner-stop`, and the `file/*` stat/`glob`/`list`/`mkdir`/
  `rename`/`canonicalize`/`write-bytes`/`write-lines`/`load` family. Each gates
  on `in_async_context()` and offloads the blocking work to a worker; top-level
  (no scheduler) behavior is byte-for-byte unchanged.
- **`file/for-each-line` / `file/fold-lines` / `file/fold-lines-bytes` stream
  their file in offloaded chunks under `async`** (instead of blocking the VM
  thread on the read), running the per-line callback back on the VM thread
  between chunks. Landing this exposed and fixed two VM-level bugs in the
  deferred-callback path: (1) a callback capturing a lexical **upvalue** read
  `nil`, because it ran from an I/O poll after its owning task had suspended —
  now the callback's open upvalues are snapshotted up front (while the owning VM
  is current, as `async/spawn` already does); (2) invoking the callback tried to
  `take` the async scheduler while it was already driving the poll (reproducible
  under a concurrent nested `async/all`) — the callback now runs synchronously on
  a foreign VM, never touching the scheduler; (3) the upvalue snapshot is now
  **transitive** — a closure captured *as data* into an async task (e.g. a
  path-builder or callback passed as an argument) has its own open upvalues
  snapshotted too, with cycle-safe termination, so it no longer errors with
  "captured variable's stack slot is not on this VM".
- **OpenAI `reasoning_effort` compat is smarter and no longer over-broad.**
  gpt-5.6+ reject a non-`none` `reasoning_effort` alongside function tools on
  `/chat/completions` ("use /v1/responses or set reasoning_effort to 'none'");
  the self-heal that learns this (`FORCE_EFFORT_NONE`) now pins effort to `none`
  **only when tools are present**, so a tool-free call to the same model keeps
  the caller's effort instead of being silently downgraded. Reasoning models
  (gpt-5 series / o-series) now drop a custom `temperature` **proactively**
  (no doomed first request), an unsupported effort **value** (`minimal`/`max`
  on gpt-5.6) is clamped to the nearest accepted tier by reading the "Supported
  values are: …" list out of the 400, and the temperature / effort-tools /
  effort-value backstops now **chain** through one bounded retry loop so a
  request tripping several at once recovers in a single turn.
- **All `*stdin*` stream operations share one interruptible owner.** Finite
  reads, line reads, `stream/read-all`, and `stream/copy` acquire FIFO ownership
  and consume one bounded buffer on every native platform, so mixing them
  cannot lose bytes already buffered by an earlier read. Runtime calls poll the
  owner structurally, so waiting on an open stdin never blocks the VM or pins a
  runtime worker; cancellation releases queued ownership promptly.
- **Installed `sema web` builds now contain their browser runtime.** The
  crates.io package, GitHub release archives, shell installer, and Homebrew
  formula embed the WASM VM and JavaScript runtime and work offline. Version
  1.30.0 exposed `sema web` but silently built every public artifact without
  these assets; installed users must upgrade to the next patch release.
- **Re-raising a caught error preserves it** (#80). `(catch e ... (throw e))`
  re-raises the condition as itself — same `:type`, `:message`, and
  `:stack-trace` — instead of wrapping it in a fresh `{:type :user}` envelope
  per layer. Errors propagating through nested cleanup guards
  (`io/with-raw-mode` → `term/with-alt-screen` → `term/with-mouse`) now surface
  as the original message instead of an escaped map-in-a-string blob. Raw
  values still wrap as user exceptions; `guard`'s semantics are unchanged.
- **Prelude macro names are usable as ordinary identifiers.** Macro expansion
  is now scope-aware: binding positions (define-sugar heads, params, `let`
  names, `match` patterns, `catch` vars) never expand, lexical bindings shadow
  same-named macros over exactly their scopes, and a program's top-level
  `define`s shadow macros across sibling forms. `(define (step n) n)` no longer
  dies with "define: expected a symbol", and `(define (phase n) n)` no longer
  silently clobbers `workflow/phase`.
- **Tool-call JSON arguments bind by declaration order** (#79). A `deftool`
  handler written as `(fn (path content) ...)` receives named JSON args in its
  declared parameter order; previously VM-compiled handlers fell back to the
  parameter map's alphabetical key order, silently swapping same-typed
  arguments. Parameter names are carried on the compiled function and shared
  refcount-only, so closure creation cost is unchanged.
- **`.semac` loading rejects empty chunks** (no terminator) at validation time
  — the one `pc`-bounds gap the load-time verifier had.
- **crates.io publishing can no longer half-publish a release.** The publish
  order missed that `sema-stdlib` now depends on `sema-fmt` (v1.30.0's publish
  needed a manual recovery run); the order is fixed and the CI guard now
  verifies dependency *order*, not just crate presence.
- **Every remaining blocking native now yields to the cooperative scheduler
  instead of freezing sibling tasks.** 1.27.0 converted the first wave
  (`http/*`, `shell`, `llm/embed`/`complete`/`classify`/`extract`); this pass
  closes out the rest of the fan-out surface so a slow call inside
  `async/spawn`/`parallel`/`pipeline` no longer stalls every other task on the
  process for its whole duration:
  - `sleep` and the `retry` combinator now yield instead of blocking. `retry`
    can't sleep-then-resume mid-native across a scheduler yield, so its
    backoff loop moves to a prelude-level Sema driver (`async/sleep` between
    attempts) in async context, sharing option parsing with the unchanged
    blocking native; the Sema-visible contract (args, return value, error on
    exhaustion) is unchanged.
  - `llm/with-rate-limit` reserves the caller's pacing slot synchronously
    before the offload starts, then spends the wait itself inside the
    already-offloaded call — never on the VM thread — so a burst of
    concurrent dispatches stays correctly staggered instead of racing to
    send the instant their independent waits elapse.
  - The remaining single-shot LLM entry points — `llm/chat` (without
    `:tools`), `llm/send`, `conversation/say`/`say-as`, `llm/summarize`, and
    `llm/compare` — route through the same `do_complete_async_yield`
    machinery `llm/complete` already used, preserving caching, usage
    tracking, budget gates, and retry semantics exactly.
  - `llm/chat` **with** `:tools` is now a non-blocking dispatcher: instead of
    the blocking `run_tool_loop`, it drives the same
    `__agent-begin/step/exec-tools/finish` machinery that powers `agent/run`,
    closing the gap where a multi-round tool conversation froze every
    sibling task for up to `max-tool-rounds × completions` — the drift the
    original non-blocking-`agent/run` plan had documented as already fixed.
    The workflow `step` macro's `:tools` branch (which just calls
    `llm/chat`) is non-blocking transitively, no changes needed. `llm/chat`'s
    args, return shape, error behavior, and tool-result correlation are
    unchanged.
  - `llm/batch` offloads the whole concurrent-provider call as one
    blocking-tier unit (its internal `join_all` across providers runs
    unchanged inside the offload); `llm/rerank` gets a new `rerank_future`
    provider hook mirroring `embed_future`, with a best-effort blocking-tier
    fallback for providers that don't implement it.
  - `git/*` offloads its subprocess like `shell` — all 8 builtins, including
    `git/ignore-matches?`'s inline call.
  - `proc/wait` and `pty/wait` offload via a registry checkout: a second wait
    on the same handle now queues behind the first (both resolve to the same
    exit code) instead of racing the child process; every other `proc/*`/
    `pty/*` op on a handle mid-wait errors clearly rather than racing it.
  - `db/*` (SQLite) offloads through a connection checkout; row→value
    conversion happens on the VM thread from an owned intermediate, never
    inside the offload. `db/last-insert-id` stays synchronous (no I/O) but
    is checkout-aware, so it reports a clear "busy" error instead of racing
    a concurrent op on the same handle.
  - File-backed `stream/*` offloads via a per-stream checkout; in-memory
    streams (`stream/from-string`, `stream/byte-buffer`, …) stay synchronous
    everywhere — nothing to offload. A runtime `stream/copy` between two
    file-backed streams fails promptly with guidance to copy in bounded chunks,
    because safely offloading both ends requires ordered dual-resource
    acquisition; a copy with only one file-backed side offloads normally. The
    direct host ABI retains its bounded synchronous file-to-file loop.
  - `kv/*`'s disk flush (the whole-store rewrite behind `kv/set`/`kv/delete`)
    offloads too, but the call still doesn't resolve until the flush
    completes — the write-through durability contract (a crash right after
    `kv/set` returns must not lose the write) holds unchanged.
  - `zip/*`, `tar/*`, `pdf/*`, and `patch/apply-file` offload their
    whole-file read/write plus CPU-bound (de)compression/parsing.
  - Every conversion keeps the synchronous/top-level path byte-identical;
    only code running inside `async/spawn` behaves differently, and only for
    the better.
- **MCP builtins offload under the cooperative scheduler** (issue #96).
  `mcp/connect`, `mcp/call`, `mcp/tools`, and `mcp/close` — and every
  `mcp/tools->sema` wrapped tool handler — now offload their JSON-RPC round
  trip and yield `AwaitIo` when called inside `async/spawn`, so a slow
  `mcp/call` in a `parallel`/`pipeline` fan-out no longer freezes sibling
  tasks. A connection's own calls still queue (MCP is one JSON-RPC pipe per
  server), but unrelated connections and non-MCP work now overlap freely. The
  top-level (non-async) path is unchanged. A task cancelled mid-call
  (`async/timeout`/`async/cancel`) tombstones the connection immediately; any
  later use of that handle fails fast with a reconnect hint.
- **`event/select` and `io/read-key-timeout` yield `AwaitIo` instead of
  blocking the scheduler in async context** (#88, PR #99). Both used to poll
  for readiness with a real blocking wait, so a "wait for input OR agent
  progress" loop parked inside `async/spawn` froze every sibling task for up
  to the whole timeout. They now arm the same `AwaitIo` yield the
  file/http/shell offloads use, re-checking readiness on every scheduler tick
  instead of blocking the OS thread (`await_io_until` in
  `sema-stdlib/src/io.rs`); the synchronous/top-level path is unchanged.
- **`http/serve` fails fast instead of silently freezing the scheduler when
  started inside `async/spawn`.** That thread IS the VM thread the
  cooperative scheduler drives every task on, so the blocking accept loop
  used to freeze every sibling task forever with no error and nothing to
  debug. A full non-blocking rearchitecture (yield-aware dispatch loop + a
  handler task per connection) is real design work, deliberately deferred —
  see `docs/deferred.md` (SRV-1). Until it lands, `http/serve` now checks
  `in_async_context()` up front and raises a clear error with a hint instead
  of hanging. The dispatch loop's pre-existing single-consumer limitation
  (one WebSocket handler idling in `ws/recv` blocks the loop from picking up
  any other connection's next request) is now documented at the call site
  and in `docs/limitations.md`.
- **`async/spawn` keeps a captured local live across the spawn boundary**
  (#104, PR #106). A `set!` to a captured local that runs *after* `async/spawn`
  but *before* the task's first read of it is now observed by the task;
  previously the detach snapshotted the upvalue cell's value at spawn time and
  severed it from the defining frame, so the task saw the stale spawn-time
  value instead of the later write. The detached cell now stays tracked to the
  still-live defining frame so subsequent writes flow into it.

## 1.30.0 — 2026-07-09

### Added

- **Full R7RS numeric tower — arbitrary-precision integers, exact rationals, and
  complex numbers** (per `docs/plans/2026-07-07-numeric-tower.md`). Arithmetic no
  longer overflows, truncates, or errors where mathematics has an answer:
  - **Bignums (arbitrary-precision integers).** `+`, `-`, `*`, `expt`, and the
    integer-division family (`quotient`/`remainder`/`modulo`/`gcd`/`lcm`) promote
    past `i64` automatically, so `(expt 2 100)` and `(factorial 100)` return the
    exact value instead of raising "integer overflow". The VM's inline `i64` fast
    paths are preserved and fall through to the tower only on overflow.
  - **Exact rationals.** Exact/exact division yields an exact reduced rational:
    `(/ 1 3)` is `1/3`, not `0.333…`; `(/ 10 4)` is `5/2`; `(+ 1/2 1/3)` is `5/6`.
    A rational whose denominator reduces to 1 collapses back to an integer.
  - **Complex numbers.** `(sqrt -1)` is `+i`; `make-rectangular`/`make-polar`,
    `real-part`/`imag-part`/`magnitude`/`angle`, and complex `+ - * /` are all
    available. A complex with an exact-zero imaginary part normalizes to a real.
  - **Exactness contagion.** Any inexact (float) operand makes the whole result
    inexact; otherwise results stay exact. `sqrt` of a perfect square is exact
    (`(sqrt 16)` ⇒ `4`), and `floor`/`ceiling`/`round`/`truncate` are
    exactness-preserving (a float argument rounds to a float).
  - **Reader literal grammar.** Rational (`1/3`), complex (`3+4i`, `+i`, `-2i`),
    radix (`#xFF`, `#o17`, `#b101`, `#d10`), and exactness (`#e`, `#i`) prefixes,
    combinable (`#e#xFF`), all round-trippable through print → read.
  - **Generalized builtins.** Comparison and sign predicates, `abs`/`min`/`max`,
    the transcendentals, `number->string`/`string->number` (radix-aware),
    `exact-integer-sqrt`, `rationalize`, the new predicates
    (`rational?`/`real?`/`complex?`/`exact?`/`inexact?`/`exact-integer?`), the
    exactness conversions (`exact`/`inexact`/`exact->inexact`/`inexact->exact`),
    and `numerator`/`denominator` all operate across the whole tower. Bitwise ops
    are bignum-aware (two's-complement via `BigInt`), and JSON encodes bignums
    natively (rationals/complex as strings).

- **R7RS language quartet** — four independent language features closing the
  remaining "is it a real Scheme?" gaps:
  - **`guard` + `raise`** — `(guard (var clause ...) body ...)` evaluates body;
    a raised condition is bound to `var` and tried against the clauses like
    `cond` (with `else`); an unmatched condition **re-raises** to the enclosing
    handler. Catches both `(raise obj)` and native runtime errors.
  - **`make-parameter` / `parameterize`** — dynamic binding with an optional
    converter; bindings restore on exit, including non-local exit via `raise`.
  - **Multiple values** — `values`, `call-with-values`, `let-values`,
    `let*-values`, `define-values`; `(values x)` is identity. (Bare multiple
    values escaping into a single-value context are R7RS-unspecified — see
    `docs/limitations.md`.)
  - **`define-syntax` + `syntax-rules`** — literal identifiers, ellipsis,
    multiple rules, and **binder-directed hygiene**: only identifiers the
    template introduces as binders are alpha-renamed, so a template `let tmp`
    cannot capture a user `tmp`, while macros that call user-defined functions
    keep working in whole-program mode.
- **Mutable containers** — `mutable-array/new` (capacity or `n fill`),
  `mutable-array/push!`, `mutable-array/get` (optional default),
  `mutable-array/set!`, `mutable-array/length`, `mutable-array/->vector`, and
  `mutable-cell/new`/`get`/`set!`. In-place mutation for hot accumulation
  loops; `push!`/`set!` return the array for chaining; `nth` works on mutable
  arrays. Equality and ordering are content-based (identity fast path,
  terminating on cyclic structures); mutable containers are rejected as map
  keys (deep check — a vector wrapping one is rejected too). Traced by the
  CORE-2 cycle collector.
- **Byte-oriented bytevector ops** — `bytes/length`, `bytes/ref`, `bytes/find`
  (byte, bytevector, or string needle), `bytes/slice`, `bytes/->string`
  (checked UTF-8), and `bytes/parse-int10` (ASCII `-?d+(.d)?` scaled ×10, the
  1BRC-style integer parser). `bytes/find`/`bytes/->string`/`bytes/parse-int10`
  take optional start/end so hot loops parse sub-ranges without slicing.
- **`file/fold-lines-bytes`** — like `file/fold-lines`, but the callback
  receives each line as a bytevector: no UTF-8 validation or string decode on
  the hot path (`\n` / `\r\n` stripped).

### Performance

- **Sema now leads Janet on every benchmark in the suite**, and is the fastest
  entry with no JIT and no native codegen in the 15-dialect 1BRC comparison
  (see `website/docs/internals/lisp-comparison.md`). PGO builds, Apple M2 Max,
  10 M rows: 1BRC-optimized 3.6 s vs Janet 5.0 s (was 8.2 s / 1.6× behind);
  1BRC-simple 6.3 s vs 10.0 s; tak 937 ms vs 1,190 ms; nqueens 1,497 ms vs
  1,704 ms. The work, roughly by impact:
  - **`TakeLocal` + owned-args callback protocol.** The compiler moves a
    never-captured local's statically-last use instead of cloning it, and
    stdlib folds (`file/fold-lines`, `file/fold-lines-bytes`, `foldl`,
    `reduce`) hand the accumulator to the callback by move — so a fold
    accumulator reaches `assoc`'s copy-on-write gate with a unique reference
    and idiomatic immutable-update loops mutate in place (1BRC-simple −38%
    with unchanged benchmark source). Aliased values still copy.
  - **`CallSelf`.** Top-level `(define (f ...))` self-recursion calls the
    current frame's own closure directly — no global-cache probe, no downcast
    (tak −25%). Tail self-calls in the same position now use the existing
    `SelfTailCall`. Guarded by the same program-wide redefinition rule as the
    intrinsics, extended to `set!`.
  - **`MutArrGet` / `MutArrSet` intrinsics** for `mutable-array/get`/`set!`
    (1BRC-optimized −10%).
  - **SmallVec argument buffers** for native calls — the per-call heap `Vec`
    at all five call sites is gone; ≤8 args live on the Rust stack (1BRC
    −8–11%).
  - **`run_inner` monomorphized over debug mode** — the release dispatch loop
    compiles out per-instruction debug hooks (tak −11–13%); the DAP path uses
    the debug instantiation.
  - **Self-tail-call optimization now applies to internal defines** (nqueens
    −4%).
  - **`string->number` fast decimal parse** — plain integers/decimals skip the
    reader round-trip, falling back for radix/rational/edge forms (1BRC-simple
    −10%).
  - **Single-allocation string construction** (`Value::string_owned`) and a
    with-capacity `string-append` fast path.
  - **PGO training corpus** now includes the byte-oriented and naive 1BRC
    tiers, so release builds lay out the new hot paths from real profiles.

### Changed

- **Bytecode format version is now `5`** (was `4`): the constant pool gains
  `BigInt`/`Rational`/`Complex` tags (`0x0D`–`0x0F`) for the numeric tower.
  Breaking for `.semac` artifacts — recompile from source.
- **Four opcodes appended** (`CallSelf` `0x46`, `TakeLocal` `0x47`,
  `MutArrGet` `0x48`, `MutArrSet` `0x49`). Append-only: existing `.semac`
  files load unchanged, but files compiled by this version may not load on
  older binaries.
- **Integer overflow promotes to a bignum instead of raising.** The catchable
  "integer overflow" error that 1.29.0 introduced for `+`/`-`/`*`/`expt` is
  gone; those operations now return the exact value (see the numeric tower
  above).
- **`mod`/`modulo` on exact integers is now floored division** (result takes
  the sign of the divisor, per R7RS): `(mod -7 2)` is `1`, where it previously
  returned the truncated `-1`. Float operands keep the IEEE truncated `%`
  (sign of the dividend) for compatibility; `remainder` is the truncated
  counterpart for integers.

### Fixed

- **`i64::MIN` negation and `i64::MIN / -1` no longer panic.** The VM fast paths
  and unary negate promote the overflowing result to a bignum
  (`9223372036854775808`) instead of aborting on the arithmetic overflow.
- **The reader's `#` correctly delimits a trailing imaginary `i`.** `3+4i#(…)`
  now splits into the complex `3+4i` and a short lambda, just as `123#(…)` splits
  into an integer and a short lambda.
- **`int`/`float` conversions accept the whole real tower.** They now convert
  bignums and exact rationals (e.g. `(int 5/2)` ⇒ `2`, `(float 1/3)`), not just
  fixnums and floats.
- **Self-tail-call optimization respects rebinding.** A `letrec`/internal
  define whose name is later rebound with `set!` (or a duplicate define) in the
  enclosing body no longer gets the direct self-call rewrite, so an escaped
  closure sees the rebound binding, per letrec* semantics. (The `letrec` case
  was a pre-existing hole.)
- **The constant folder respects same-unit redefinitions.** A program that
  redefines a foldable builtin at top level — `(define not (lambda (x) x))
  (not 1)` — no longer has constant-argument calls folded with the builtin's
  semantics. (Cross-unit redefinition via `load`/REPL remains a documented
  limitation.)
- **`sema disasm --json` no longer desyncs.** The JSON bytecode walk advanced
  `LoadGlobal` by the wrong operand width and lacked arms for the call
  opcodes, panicking mid-chunk on self-calls.
- **`guard` re-raise, parameter restore, and hygiene edge cases** are covered
  by an adversarial test battery (see PR #75 for the full list).

## 1.29.0 — 2026-07-08

### Changed

- **Package registry (`pkg/`) now runs on SQLite, PostgreSQL, and MySQL from one
  binary**, with a clean Data Access Layer (per
  `docs/plans/2026-07-05-pkg-dal-multi-engine.md`). The engine is inferred from
  the `DATABASE_URL` scheme; `db::connect()` applies SQLite-only tuning where
  relevant and runs SeaORM programmatic migrations (`src/migration/`) that emit
  correct DDL per engine, replacing the SQLite-dialect `migrations/*.sql`. All
  database access moved out of handlers into per-aggregate modules under
  `src/dal/` (`packages`, `versions`, `owners`, `deps`, `users`, `sessions`,
  `tokens`, `reports`, `audit_log`, `oauth`, `downloads`, `admin`, `sync_log`,
  `time`); handlers are now parse/authorize → call DAL → shape response and
  contain no SQL. Portability is by construction: timestamps are generated in
  Rust (no `datetime('now')`/`CURRENT_TIMESTAMP`), upserts use SeaORM
  `on_conflict`, and any raw SQL is standard and parameterized. `make
  test-all-drivers` runs the suite against all three engines. Removed the unused
  `SESSION_SECRET` config. HTTP behavior is unchanged.

### Security

- **Package registry (`pkg/`) — stored-XSS-to-admin-takeover and secret-default
  fixes (from an adversarial review).** Published package names are now
  validated against a strict allowlist (`[A-Za-z0-9._-]`, alnum-bounded, no
  `..`) on both CLI publish and GitHub link; previously a name taken verbatim
  from the URL was interpolated into the package page's Alpine `x-init`/`@click`
  JavaScript, so a crafted name (e.g. `');fetch('/api/v1/admin/users/…/role',
  {method:'PUT',body:'{"is_admin":true}'})//`) could run in an admin's browser
  and self-promote to admin. `repository_url` is now required to be `http(s)`
  (blocks a `javascript:` link on the package page). The server refuses to boot
  when GitHub OAuth is enabled but `OAUTH_TOKEN_KEY` is left at the insecure
  compiled-in default (stored GitHub tokens are AES-encrypted with it). The
  webhook handler returns a uniform `403` for an unknown repo so the status code
  can't be used to enumerate linked repositories. Removed the unused
  `SESSION_SECRET` config (sessions use opaque random DB-backed ids; the key was
  never referenced).
- **Package registry (`pkg/`) auth hardening ahead of live deploy.** Logout now
  deletes the session row server-side, so a captured session cookie can no
  longer be replayed after the user logs out (previously the cookie stayed
  valid in the DB for its full 7-day lifetime). The GitHub OAuth `return_to`
  parameter is restricted to same-site paths (`auth::sanitize_return_to`),
  closing an open redirect where `/auth/github?return_to=https://evil.com`
  would bounce a logged-in user off-site. The webhook handler now refuses a
  push when the linked package has an empty/missing webhook secret, instead of
  validating the signature against an attacker-computable empty-key HMAC.
  Session cookies gain the `Secure` attribute automatically when `BASE_URL` is
  `https://` (kept off for local `http://` dev). Added regression tests for
  each, alongside the existing admin-authorization coverage.

### Fixed

- **Deep recursion no longer aborts the process.** Re-entrant native→VM calls
  (a Sema function that maps over its children) and printing/serializing deeply
  nested values (`str`, `json/encode`, `pprint`) consumed the OS thread stack
  per level and hit an uncatchable SIGABRT. Those recursion points now grow the
  stack on demand (`sema_core::stack::maybe_grow`, via `stacker`; a plain call
  on wasm), so deep-but-finite work completes and true runaways still hit the
  catchable frame guard.
- **Integer overflow raises instead of silently wrapping.** `+`, `-`, `*`, and
  `expt` on i64 now return a catchable "integer overflow" error (checked
  arithmetic in the stdlib, VM, and constant folder) rather than wrapping to a
  wrong number — consistent with `abs` on `i64::MIN`. `expt` also no longer
  truncates its exponent (`(expt 2 4294967296)` was computing 2^0).
- **Int↔float comparison is exact above 2^53.** `=`/`<`/`>`/`<=`/`>=` between an
  int and a float compared via a lossy `as f64` cast, so e.g.
  `(= 9007199254740993 9007199254740992.0)` was `#t`. They now compare exactly.
- **A computed `-0.0` is the same map key as `+0.0`.** Map ordering distinguished
  signed zeros (via `total_cmp`) while `=` and hashing treated them equal, so a
  value stored under `-0.0` silently vanished from lookups. `Ord` now normalizes
  signed zeros to match.
- **`string/pad-left`/`string/pad-right` pad by display width.** They counted
  codepoints, so a CJK/emoji cell (`日本語`) ended up wider than an ASCII cell
  padded to the same target, misaligning every column layout. They now use the
  same display-width measure as `string/width`.
- **`sema pkg` now retries transient registry failures instead of aborting the
  install.** All registry HTTP calls (install/download, package info, publish,
  search, yank) go through a shared client with connect/request timeouts and a
  bounded retry loop (up to 4 attempts) for HTTP 429, 5xx, and network/timeout
  errors. On 429 the server's `Retry-After` is honored (clamped); otherwise the
  delay backs off exponentially with jitter. Previously a single 429 or blip
  anywhere in dependency resolution failed the whole install. Regression tests:
  `send_with_retry_*` and `jittered_stays_within_bounds` in `pkg.rs`.

- **`time/format` no longer aborts the process on an invalid format string**
  (`"%"`, `"%Q"`, `"%-8"`, …). chrono's `DelayedFormat` panics inside
  `Display::to_string` for bad specifiers; formatting now goes through
  `fmt::Write` and surfaces a `SemaError` with a strftime hint, matching
  `time/parse`. Regression tests: `time_format_err_*` in `eval_io_test.rs`.

- **VM: HOF callback dispatch no longer strands closures on a foreign stack**
  (panic at `vm.rs` `LOAD_UPVALUE`, or silent wrong-slot reads/writes when the
  bad index happened to be in bounds). Root cause: `try_run_on_current_vm`
  compared the dispatched closure against the paused VM's *frame-dynamic*
  `globals`/`functions` — left stale by `run_nested_closure` — so a
  same-interpreter callback could be spuriously declined and run on a fresh VM,
  where any *transitively* reached closure with still-open upvalues
  dereferenced the paused VM's stack coordinates. Surfaced by `sema-log`'s
  appender dispatch (`for-each` over closures in module state, one capturing a
  local); the same decline also silently dropped `set!` write-back through any
  imported HOF wrapper (`(hof/each (fn (x) (set! n ...)) xs)` left `n`
  untouched). Fix: compatibility is now root-env identity ("same interpreter
  universe"), keyed on the root env's `bindings` allocation — module envs
  parent to fresh `Rc` clones of the root, so the `Env` pointer itself is not
  an identity — with per-frame env/table restore making cross-module nested
  runs correct by construction. `run_nested_closure` saves/restores
  `globals`/`functions`, and out-of-bounds open-upvalue access raises a
  catchable error instead of panicking. Regression tests:
  `test_hof_dispatch_open_upvalue_{deep_nesting_no_panic,shallow_write_back}`,
  `test_imported_hof_wrapper_set_write_back`,
  `test_imported_hof_transitive_closure_no_slot_clobber`.

- **Package registry (`pkg/`) pre-deploy hardening** (per
  `docs/plans/2026-06-09-pkg-registry-predeploy-hardening.md`): publish is now
  atomic — package, owner, version, and dependency rows are written in a single
  transaction, and dependency-insert errors propagate instead of being silently
  swallowed (previously a version row could commit with missing dependency
  rows). Uploads are validated up front: gzip magic bytes required, dependency
  count capped (`MAX_DEPENDENCIES`, default 64), `version_req` strings parsed
  with `semver`, and malformed metadata JSON rejected with 400 instead of
  silently dropping dependencies/description. `blob::store` returns IO errors
  as 500s instead of panicking the handler. Also fixed axum's 2 MB default
  body cap silently overriding `MAX_TARBALL_BYTES` on the publish route, and
  consolidated API error responses into a shared `ApiError` type.

### Added

- **HTTP client: binary bodies, downloads, and multipart uploads.** The request
  body may now be a **bytevector** (sent as raw bytes); `{:as :bytes}` returns
  the response `:body` as a bytevector (binary downloads — pair with
  `file/write-bytes`); and `:multipart` in the options map sends a
  `multipart/form-data` body for file uploads
  (`{:name .. :content <string|bytevector> :filename ..? :content-type ..?}`).
  This unblocks wrapping voice/media/document services (audio, images, PDF
  upload/download) from Sema.
- **HTTP QUERY method (RFC 10008)**, in both the client and the web server.
  `http/query` sends a QUERY request (safe + idempotent like GET, with a body
  like POST); `http/request` now accepts any valid method token (QUERY, OPTIONS,
  …); and the router matches `:query` routes. The HTTP client tests no longer
  depend on httpbin — they run against an in-process mock server and are no
  longer `#[ignore]`d.
- **Playground deep-links to examples via `?example=`.** Loading the playground
  with an `?example=` query param auto-opens that example, making a URL a
  shareable direct link to a specific example. The value accepts either the full
  id (`?example=getting-started/quicksort.sema`) or a bare filename
  (`?example=quicksort.sema`), case-insensitively and with an optional `.sema`
  suffix; an unknown value falls back to the restored last-session state.
- **WebSocket client (`ws/*`).** Connect to `ws://`/`wss://` servers with
  `ws/connect` (options map: `:headers`, `:subprotocols`, `:timeout`, `:retries`,
  `:retry-backoff-ms` with exponential backoff), then `ws/send`, `ws/recv`,
  `ws/recv-timeout`, `ws/ping`, `ws/close`, and `ws/connected?`. A connection is a
  closeable stream, so the new `with-open` macro (a RAII alias of `with-stream`)
  closes it on both the normal and error paths. `ws/send` accepts a string (text),
  a bytevector (binary), a map (JSON text), or explicit framing (`{:text …}`,
  `{:binary …}`, `{:json …}`); `ws/recv` returns a tagged map (`{:text …}`,
  `{:binary …}`, `{:close …}`, or `nil` once drained) for `match`, and
  `ws/recv-timeout` returns `:timeout` distinct from `nil`. The `ws/listen` macro
  drives an evented receive loop dispatching to
  `:on-open`/`:on-message`/`:on-close`/`:on-error` and returns a promise to await.
  Top-level calls block; inside an `async/spawn` task they yield cooperatively,
  mirroring the HTTP client's offload model. Gated on the `network` capability.
  Also runs in the **browser** (Sema Web / WASM) over the native `WebSocket`:
  `ws/connect`, `ws/send`, `ws/close`, `ws/connected?`, and `ws/listen` all work
  there; the pull-based `ws/recv`/`ws/recv-timeout` stay native-only (the browser
  main thread can't block — receive via the evented `ws/listen`), and only
  `:subprotocols` of the connect options apply in the browser. **Binary frames
  round-trip end-to-end** — client, browser, and the server-side `:ws` handler
  all carry binary: server `:send` accepts a bytevector (binary frame) and
  `:recv` surfaces a binary frame as a bytevector (text frames stay strings),
  and browser `ws/send`/`ws/listen` marshal bytevectors as `Uint8Array` across
  the WASM boundary. The server side (`:ws` routes / `http/websocket`) already
  shipped. (#49)
- **Self-tail-call optimization: named-let loops no longer birth a self-reference
  cycle (issue #62).** A self-recursive named-let / `letrec` loop whose name is
  referenced only in tail-call position no longer captures itself as an upvalue.
  The resolver detects the pattern and elides the self upvalue
  (`VarResolution::SelfFn`); the compiler emits a new `SelfTailCall` opcode that
  reuses the running frame's own closure instead of `LoadUpvalue`+`TailCall`. This
  removes the CORE-2 self-reference cycle (ADR #66) at its hottest source — every
  loop *entry* previously birthed a 3-node cycle for the collector to trace and
  sever — and lets pure counter loops reach zero upvalues (skipping cycle-candidate
  registration entirely). Measured ~22% faster on `mandelbrot.sema` (named-let per
  pixel) with identical output. The optimization is conservative: it does not fire when
  the loop name escapes (stored, passed, returned, `set!`, captured by an inner
  lambda, or used in non-tail position) — those keep the real self-capture.
  Verified by resolver/compiler unit tests, end-to-end eval oracles (including the
  upvalue-index remap when a loop also captures outer variables), a `.semac`
  round-trip + verifier test, and `gc_stress_test` no-cycle assertions.
- **Sema Web — run Sema apps in the browser.** The new `@sema-lang/sema-web`
  package embeds the WASM VM in the browser with reactive state
  (`state`/`computed`/`watch`), SIP markup (hiccup-style vectors), a component
  system (`defcomponent`/`mount!`), and `dom/*`, `store/*`, `router/*`, `css/*`,
  and browser `llm/*` namespaces. `@sema-lang/llm-proxy` ships drop-in Vercel /
  Netlify / Cloudflare / Node adapters so browser `llm/*` calls reach real
  providers with server-side keys. See the
  [Sema Web guide](https://sema-lang.com/docs/web/).
- **`sema web` — zero-config dev server.** `sema web app.sema` serves an app in
  the browser with no bundler and no `npm install`: it embeds the browser runtime
  (WASM VM + JS bundle) in the binary, serves your app, hot-reloads on file
  change, and proxies `llm/*` to real providers using your environment keys.
  Multi-file apps (that `import` other modules) are compiled to a `.vfs` on the
  fly and resolve automatically, and a browser error overlay surfaces Sema errors
  on the page. Options: `--port`, `--host`, `--no-open`, `--no-llm`. See the
  [Dev Server guide](https://sema-lang.com/docs/web/dev-server).
- **Automatic port fallback for `http/serve`.** Pass `{:port-fallback true}` and
  a taken port advances to the next free one instead of failing;
  `{:on-listen (fn (info) …)}` reports the bound `{:host :port :url}` (handy for
  printing a URL or opening a browser). Off by default (backward-compatible); the
  notebook server opts in. See the
  [Web Server docs](https://sema-lang.com/docs/stdlib/web-server).
- **Transitive dependency resolution for `sema pkg`.** `sema pkg install` (and
  `add`/`update`/`remove`) now walks each dependency's own `[deps]` and installs
  the whole graph, instead of only the project's top-level manifest — no more
  hand-flattening a dependency tree into your own `sema.toml`. Diamond conflicts
  resolve deterministically: direct deps always win over transitive requests,
  semver-compatible transitive versions pick the higher one, and incompatible
  majors / conflicting git refs hard-error asking for an explicit override.
  `sema.lock` records a per-entry `direct` flag (additive; defaults to `true`
  when absent, so existing lock files are unaffected) so `--locked` and
  `sema pkg list` can distinguish direct from transitive packages.
- **CORE-2 fixed: cycle-collecting garbage collector.** Sema now reclaims reference
  cycles — a synchronous Bacon–Rajan cycle collector (ADR #66; design + measurements
  in `docs/plans/2026-07-02-core2-gc.md`) runs over the existing `Rc` heap with a
  creation-time candidate registry, reclaiming garbage cycles by severing the one
  mutable cell every Sema cycle must pass through (env bindings, upvalue cell, thunk
  `forced`, promise state, channel buffer, multimethod table) and letting ordinary
  `Rc` drops cascade. What users get: **long-lived sessions stop leaking** — REPL,
  notebook server, HTTP/MCP servers, and long-running agents that define recursive
  local helpers every turn (previously 260 B leaked per recursive closure, forever)
  now stay memory-bounded, and **interpreter teardown frees everything** (previously
  every `Interpreter` drop leaked its entire global env, ~168 KB, even with zero
  user code — fatal for embedders and notebook kernel resets). Measured by the
  counting-allocator oracles in `crates/sema/tests/leak_test.rs` (all seven green):
  recursive-closure churn 260 B/iter → ~0 (bounded); teardown ~168 KB/drop → 0 B/drop
  (no defines, macro-injected consts, module imports) and bounded with user defines;
  1M-iteration churn RSS 303.7 MB → 16.0 MB. Collection runs at safe points (closure/
  data-birth registry threshold, top-level eval return, notebook cell + kernel reset,
  agent-turn boundary, scheduler idle, `Interpreter::drop`) plus on demand via the new
  **`gc/collect` and `gc/stats` builtins** and the REPL `,gc` command. Perf gate
  (interleaved hyperfine A/B vs the pre-collector baseline): closure bookkeeping
  ≤1.6% on storm/upvalue-counter/fold; numeric within noise (tak's +0.9% shows
  all-zero `gc/stats` — layout noise); reclamation costs ~326 ns per collected cycle
  at 1.73× the *leaking* baseline's wall time on the churn canary; mandelbrot pays
  +12% because its named-`let` loops birth a real cycle per entry — the baseline
  leaks on it, and issue #62 (self-tail-call optimization) is the planned
  elimination. Load-bearing invariant established in M1 (AGENTS.md, I2): a
  `NativeFn`'s boxed closure must never strongly capture anything that can
  transitively hold a `Value`/`Env` — traceable state belongs in `NativeFn.payload`;
  the ~11 `__vm-*`/tool/agent delegates now capture their home env `Weak`. No object
  headers, no color bits, no change to `Value`'s NaN-boxing, `Value::drop`, or the
  strong-reference graph user code sees.

- **`otel/configure` — turn on tracing from Sema code.** Telemetry no longer
  needs environment variables: `(otel/configure {:endpoint "..." :key "sk_..."})`
  points Sema at an OTLP backend (or a JSONL file via `:file`) from inside a
  script. `:key` becomes an `Authorization: Bearer` header; `:headers` takes a
  map or a pre-formatted string; `:service-name`, `:environment`, `:release`, and
  `:capture-content` mirror their env vars. Installs one provider per process and
  returns `#t` when it turned tracing on (env config, if present, still wins).
  See the [Observability guide](https://sema-lang.com/docs/llm/observability#configuring-from-sema-code).
- **MCP client.** Sema can now act as an MCP *client*, not just a server, over
  every standard transport. `mcp/connect` picks the transport from its config:
  `:command` spawns a **stdio** server (gated on the `process` capability;
  credentials via the `:env` map), `:url` connects to a remote server over
  **Streamable HTTP** (gated on `network`; MCP spec `2025-11-25`, with
  `Mcp-Session-Id` / `MCP-Protocol-Version` handling and JSON-or-SSE responses),
  and it auto-falls-back to the deprecated 2024-11-05 HTTP+SSE transport when a
  server only speaks that. `mcp/tools` lists tools, `mcp/call` invokes one,
  `mcp/close` disconnects, and `mcp/tools->sema` converts a server's tools into
  the exact value shape `deftool` produces so `defagent` consumes external MCP
  tools with no agent-loop changes (`isError` surfaces as an error).
- **MCP client OAuth 2.1 login.** Remote servers that require authorization are
  handled natively per the MCP authorization spec: on a `401`, Sema discovers the
  authorization server (RFC 9728 protected-resource metadata → RFC 8414/OIDC
  metadata), registers a client (RFC 7591 dynamic registration, a pre-registered
  `:auth {:client-id …}`, or a cached one), and runs the Authorization-Code +
  PKCE-S256 flow over an RFC 8252 loopback redirect — opening the system browser,
  binding `resource=` (RFC 8707), then exchanging the code for tokens. Tokens are
  cached in the OS keychain (with a `0600`-file fallback), so later connects are
  silent; expired tokens are refreshed automatically. A headless RFC 8628
  device-authorization flow and a bring-your-own-token option (`:headers`) are
  also supported. `sema mcp login <url>` (with `--device` / `--client-id`) and
  `sema mcp logout <url>` manage credentials from the CLI. A mid-session `401`
  (expired token) or `403 insufficient_scope` re-authorizes and retries the call
  transparently — refreshing, or stepping up to the union of scopes — on both the
  Streamable-HTTP and legacy HTTP+SSE transports. Set `SEMA_MCP_TOKEN_STORE=file`
  to force the `0600`-file store instead of the OS keychain (handy on headless
  boxes or to avoid repeated keychain prompts while developing).
- **MCP tool-call cassettes.** MCP `tools/call` results record and replay through
  the same cassette tape as LLM calls (`llm/cassette-load`/`llm/cassette-save`,
  or the `SEMA_LLM_CASSETTE` env var), keyed by a hash of the server identity,
  tool, and arguments — so an agent-over-MCP flow can be captured once and
  replayed offline/deterministically in CI, with no network or live server.

- **Agent & TUI host primitives** (issue #53) — the building blocks for
  self-hosted terminal apps written in Sema (see the
  [Sema Coder](https://github.com/HelgeSverre/sema/tree/main/examples/sema-coder)
  reference app; the primitives are documented per module under the
  [standard library reference](https://sema-lang.com/docs/stdlib/)):
  - **Terminal screen control** — `term/enter-alt-screen`, `term/leave-alt-screen`,
    `term/clear`, `term/clear-line`, `term/clear-below`, `term/move-to`,
    `term/write-at`, `term/cursor-home`, `term/hide-cursor`, `term/show-cursor`,
    `term/save-cursor`, `term/restore-cursor`, `term/enable-mouse`,
    `term/disable-mouse`, `term/set-title`, `term/bell`, `term/flush`.
  - **Streaming subprocesses** — `proc/spawn`, `proc/read-stdout`,
    `proc/read-stderr`, `proc/write-stdin`, `proc/close-stdin`, `proc/wait`,
    `proc/exit-code`, `proc/running?`, `proc/kill`, `proc/close`.
  - **Pseudo-terminals** — `pty/spawn`, `pty/read`, `pty/write`, `pty/resize`,
    `pty/wait`, `pty/exit-code`, `pty/running?`, `pty/kill`, `pty/close`.
  - **Event loop** — `event/select` (over `:key`/`:proc`/`:timer` sources) and
    `time/tick`.
  - **File watching** — `fs/watch`, `fs/watch-events`, `fs/unwatch`.
  - **Diff & patch** — `diff/unified`, `diff/parse`, `diff/apply`, `diff/hunks`,
    `diff/stat`, `patch/apply-file`.
  - **Read-only git** — `git/root`, `git/current-branch`, `git/status`,
    `git/changed-files`, `git/diff`, `git/diff-files`, `git/recent-files`,
    `git/ignore-matches?`.
  - **Sema reflection & diagnostics** — `read/string`, `read/all`,
    `format/form`, `sema/check-string`, `sema/check-file` (diagnostics as data).
  - **Secrets & redaction** — `secret/detect`, `secret/redact`, `pii/detect`,
    `redact/spans`, `hash/digest`.
  - **Archives** — `gzip/compress`, `gzip/decompress`, `zip/create`,
    `zip/extract`, `zip/list`, `tar/create`, `tar/extract`.
  - **Markdown & HTML** — `markdown/to-html`, `markdown/headings`,
    `markdown/frontmatter`, `html/parse`, `html/select`, `html/select-text`,
    `html/text`.
  - **Path safety & config** — `path/canonicalize`, `path/relative-to`,
    `path/within?`, `sys/config-dir`.
  - **Display-aware text** — `string/width` (terminal display columns; wide-char
    and ANSI aware) and `string/word-wrap` (width-aware word wrapping).
  - **Rich terminal input** — `io/read-key` now decodes the kitty keyboard
    protocol (modifier reporting as an optional `:mods` list) and SGR mouse
    reports (`{:kind :mouse …}`), both backward compatible; opt in with
    `term/enable-kitty-keys!` / `term/disable-kitty-keys!` (mouse via the
    existing `term/enable-mouse`, which now also reports drag).
  - **Terminal setup guards** — `term/with-alt-screen`, `io/with-raw-mode`, and
    `term/with-mouse` run a body and *always* restore the terminal on exit (even
    if the body throws), so a crash can't leave the shell in raw mode / the alt
    buffer / with mouse reporting on. Compose them outermost-restores-last.
- **Streaming agent turns** — `agent/run` accepts an `:on-text` callback that
  streams the assistant reply token-by-token (in addition to `:on-tool-call`),
  so front-ends can render a reply as it arrives.
- **`string->bytevector` / `bytevector->string`** — intuitive aliases for
  `string->utf8` / `utf8->string` (a Sema string encodes to its UTF-8 bytes).
- **Sema Coder** (`examples/sema-coder/`) — a terminal coding agent written in
  Sema: a full-screen, frame-diffed TUI with a fuzzy `/` command palette, live
  streaming, mouse-wheel scrolling, resize handling, and an extensible
  slash-command registry + single-file JSON config (falls back to a plain
  line-based REPL when stdout isn't a TTY).
- **Conversation inspection, surgery, search & prompt algebra** (issue #12) —
  15 builtins for working with conversations as data: `conversation/length`,
  `conversation/turns`, `conversation/models-used`, and `conversation/stats`
  inspect a conversation; `conversation/remove`, `conversation/insert`,
  `conversation/replace`, and `conversation/map-role` edit it non-destructively;
  `conversation/search` / `conversation/find` locate messages; and the prompt
  algebra `prompt/diff`, `prompt/union`, `prompt/intersection`,
  `prompt/difference` compare message sets by role+content. `conversation/cost`
  reports the billed total.

### Fixed

- **`llm/stream` over `http/stream` streams progressively without panicking.**
  The SSE channel was bounded and used a blocking send, which panicked ("cannot
  block the current thread from within a runtime") when a handler fed tokens from
  inside a provider's async runtime. It is now an unbounded, non-blocking channel,
  so LLM tokens flow to the client as they arrive. WebSocket/file/raw responses
  are unchanged.
- **Robust module/import resolution in embedded and `.vfs` contexts.** Imports
  written `./x`, `../x`, subdirectory, and nested-relative paths now resolve
  correctly from a `sema build` standalone binary or a browser `.vfs` archive —
  previously only an exact plain relative key matched, so multi-file apps broke
  once bundled. Every spelling of a module normalizes to one key (so diamonds
  dedup to a single evaluation), and a circular `(load ...)` now errors gracefully
  instead of overflowing the stack.
- **Conversation cost/usage is real, not estimated.** `conversation/say` now
  folds each turn's actual provider `usage` into the conversation, so
  `conversation/cost` and `conversation/stats` report the billed token/cost sum.
  When no turn recorded a priced usage, `conversation/cost` returns `nil` rather
  than falling back to a character-count estimate (issue #12).
- **`sort` is type-safe and numerically correct without a comparator.**
  Comparator-free `(sort xs)` previously delegated to an internal tag order, so
  mixed int/float lists sorted every int before every float regardless of value
  (`(sort (list 3 1.5))` → `(3 1.5)`) and heterogeneous lists
  (`(sort (list 3 "a" 1))`) returned a silent, non-portable ordering. Now ints
  and floats compare as one numeric family by value, every other element must
  share its kind, and mixing unrelated types raises a type error pointing at
  `sort-by` / a 2-arg comparator. Deliberate cross-type ordering via an explicit
  comparator is unchanged.
- **`str` is now a real alias of `string-append`.** The two builtins had
  byte-identical but separately copy-pasted implementations; `str` is now
  registered as an alias of `string-append` (matching how `string/append`
  already works). Behavior is unchanged — `str`, `string-append`, and
  `string/append` remain interchangeable.
- **`path/within?` could be fooled by a symlink.** For a path that doesn't exist
  yet (the "agent about to write a new file" case) it now resolves the deepest
  existing ancestor — so a symlink inside the sandbox can't escape it — and no
  longer rejects legitimate paths under a symlinked prefix (e.g. macOS
  `/var`→`/private/var`).
- **`term/strip` swallowed text after non-SGR sequences.** It now parses full CSI
  and OSC sequences (cursor moves, clears, titles), not just colors.
- **Arrow/navigation keys could leak as literal characters.** `io/read-key` reads
  unbuffered from the raw fd so escape-sequence continuation bytes stay visible to
  `select()`, fixing intermittent `^[[C`-style leakage under fast terminals.
- **Streamed tool calls were dropped (Anthropic).** `stream_complete` now
  assembles `tool_use` blocks into `tool_calls`, so a streaming `agent/run` turn
  can call tools.
- **Multi-turn tool history failed on re-send.** `agent/run`'s `:messages`
  round-trip now preserves assistant `tool_calls` and the tool-result
  `tool_call_id`/name, so a conversation that used a tool no longer errors on the
  next turn (e.g. Anthropic `tool_use_id` validation).
- **Archive extraction could silently overwrite.** `zip/extract` / `tar/extract`
  reject two entries that map to the same target; `diff/apply` folds hunk drift
  into its offset; `sys/which` honors `PATHEXT` on Windows.
- **`sema/check-string` / `sema/check-file` dropped diagnostic detail.** A reader
  error carrying a hint was wrapped, so the result reported a generic `:code
  "error"` with no `:span`; it now classifies the root error and returns `:code
  "syntax"` with the `:span` — important for agent repair loops.

### Docs and Website

- **Consolidated duplicate builtin doc entries.** Thirteen builtins
  (`odd?`, `even?`, `zero?`, `positive?`, `negative?`, `=`, `vector?`,
  `record?`, `first`, `rest`, `nth`, `length`, `assoc`) each had two doc files
  filed under different modules. Because LSP hover and REPL apropos index by
  name, only one of each pair was ever surfaced while the other silently drifted;
  each is now a single entry with the richer content merged in. The merged
  `assoc` entry documents both its map-update and association-list forms.
- **Clarified `sys/os` vs `sys/platform`.** Docs (builtin index and website)
  now explain that `sys/os` returns the raw, open-ended OS name
  (`"ios"`/`"android"`/`"freebsd"`/…) while `sys/platform` normalizes to the
  closed set `"macos"`/`"linux"`/`"windows"`/`"unknown"`.

### Repository

- **Editor plugins split into their own repos.** The editor plugins and the
  tree-sitter grammar moved out of the monorepo into dedicated repositories under
  the [`sema-lisp`](https://github.com/sema-lisp) org, each with its own CI and
  publishing: `vscode-sema`, `zed-sema`, `intellij-sema`, `emacs-sema`,
  `helix-sema`, `sema.nvim`, `sema.vim`, `tree-sitter-sema`, and a new
  `sublime-sema` (Sublime Text support). Beyond syntax highlighting, several
  plugins now wire up Sema's built-in language server (`sema lsp`), debugger
  (`sema dap`), and MCP server (`sema mcp`). The `editors/` tree and its
  build/publish workflows were removed from this repo, and the editor docs
  (`README`, [sema-lang.com/docs/editors](https://sema-lang.com/docs/editors))
  now point at the org repos.

## 1.28.1

### Fixed

- **Dynamic workflow resume is safer.** Checkpoint writes now resume lazily:
  when a checkpoint memo exists, `(checkpoint :key expr)` returns the stored
  value without evaluating `expr` again. Checkpoint journal events also carry
  the resume `content_key`, so checkpoint memo files can be inspected and
  invalidated with the same model as agent leaves.
- **Workflow memo keys now include workflow source and `--args`.** Editing the
  workflow or changing run arguments invalidates stale memo hits automatically,
  while unchanged leaves still resume per-leaf.
- **Workflow-declared sandbox permissions are enforced.** `defworkflow`
  metadata can declare `:permissions` using the same syntax as `--sandbox`
  (`strict`, `all`, `none`, or comma-separated denial capabilities such as
  `no-fs-write,no-network`). Workflow permissions can only tighten the
  caller's sandbox; they cannot loosen a stricter CLI sandbox or
  `--allowed-paths` setting.
- **Crates.io publish order includes `sema-workflow`.** The publish workflow
  now publishes the workflow runtime crate before crates that depend on it.

### Docs and Website

- **Workflow documentation caught up with the runtime.** The workflow guide,
  agent-facing docs, CLI sandbox reference, builtin docs, changelog, and
  deferred notes now document `:permissions`, checkpoint resume behavior,
  memo invalidation, and the complete workflow permission list. The abbreviated
  `:perms` metadata spelling is not documented or accepted.
- **Website rendering fixes.** The notebook feature page has more stable
  shortcut layout, the website logo color is fixed, and generated Open Graph
  images are deterministic by using vendored fonts and blocking external font
  requests during generation.
- **Docs/site maintenance.** Architecture docs now include the `sema-workflow`
  crate, the workflow docs have an Open Graph image, and the playground loading
  screen has a small rotating Lisp-joke set.

## 1.28.0

### Added

- **7 new chat/inference providers.** DeepSeek (`DEEPSEEK_API_KEY`),
  OpenRouter (`OPENROUTER_API_KEY`), Together AI (`TOGETHER_API_KEY`),
  Fireworks AI (`FIREWORKS_API_KEY`), Cerebras (`CEREBRAS_API_KEY`),
  SambaNova (`SAMBANOVA_API_KEY`), and Perplexity (`PERPLEXITY_API_KEY`).
  All are OpenAI-compatible and auto-configured from env vars.
  `llm/configure`, `llm/auto-configure`, and `llm/with-fallback` support them.
- **3 new embedding/reranking providers.** Nomic (`NOMIC_API_KEY`),
  Together AI, and Fireworks AI now support embeddings and reranking via
  `llm/configure-embeddings` and `llm/auto-configure`. New `RerankDialect`
  variants for each provider's wire format.
- **`:int` type validation in `llm/extract`.** The `:int` type tag is now
  properly validated — accepts integers and whole-number floats, rejects
  other types.
- **`[:type]` list syntax in `llm/extract` schemas.** A field spec like
  `{:authors [:string]}` is now sent to the model as "array of string" and
  validated as a list where each element matches the inner type.

### Fixed

- **`llm/configure-embeddings` now wires reranking.** Previously, configuring
  embeddings via `llm/configure-embeddings` for Jina, Voyage, or Cohere did
  not call `.with_rerank()` or `set_rerank_provider()`, so `llm/rerank` would
  fail with "does not support reranking". All three providers now correctly
  set up reranking when configured via this path.
- **`llm/extract` and `llm/classify` are now sandbox-gated with `Caps::LLM`.**
  Previously only `llm/extract-from-image` was gated. Text-based extraction
  and classification made LLM API calls even when the sandbox denied `Caps::LLM`.
- **Dynamic workflows.** `defworkflow` / `phase` / `step` / `checkpoint` /
  `parallel` / `pipeline` — a journaled, resumable agentic-workflow runtime.
  Define multi-phase LLM workflows as ordinary Sema code; the runtime journals
  every event to a frozen JSONL run directory (`.sema/runs/<run-id>/`), enforces
  budget caps (`:tokens` / `:usd`), and supports `--resume` via content-keyed
  memo sidecars. `sema workflow run` / `view` / `index` / `check` CLI commands.
  A web viewer (`sema workflow view`) renders live runs with a SQLite cross-run
  index. `sema workflow check` statically validates workflow files without
  evaluating them — catches arity traps and layout issues before a run.
  Doc entries for all workflow builtins are available in LSP hover/completion.
  Feature page at [/feature/workflows](https://sema-lang.com/feature/workflows).
- **`:stack-trace` on caught error maps.** The VM now captures the call stack
  at error time and serializes it as a `:stack-trace` field on caught error
  maps — a list of `{:name :file :line :col}` frame maps, innermost first.
  For inline opcodes (`+`, `-`, `car`, etc.), a synthetic intrinsic frame is
  synthesized by decoding the opcode at the failing PC. TCO-bounded: tail
  calls reuse frames, so the trace stays small even for deep recursion.
  Source spans are now threaded through the main eval path
  (`run_exprs_on_vm`) via `compile_program_with_spans_and_natives`, so
  function frames carry `:line` and `:col` from the original source.

### Fixed

- **`pretty_print` no longer double-serializes values.** `pretty_print` called
  `format!("{value}")` to check if the compact form fit, then `pp_value` repeated
  the same `format!` at `indent=0` when it didn't — walking and stringifying the
  entire tree twice. The redundant check is removed; `pp_value` handles it
  directly. Affects every REPL result, DAP variable inspection, and WASM
  playground output.
- **Runtime `/` now matches the constant folder for large integers.** The
  optimizer used exact `i64` division while the runtime converted to `f64`
  first, causing `(/ 9007199254740993 1)` to return different results depending
  on whether the operands were compile-time constants. A two-integer fast path
  in the runtime `/` uses exact `i64` division when `a % b == 0`, falling back
  to `f64` for non-whole results. `+`, `-`, `*` were unaffected (both paths
  already used `i64`).
- **`ValueViewRef` — zero-refcount trait impls.** `PartialEq`, `Hash`, `Ord`,
  `Display`, and `pp_value` previously used `view()` which calls
  `Rc::increment_strong_count` + `Rc::from_raw` (and a matching decrement on
  drop) for every heap-typed `Value` comparison. A new `ValueViewRef<'a>` enum
  and `view_ref()` method use `borrow_ref` (raw pointer deref) instead,
  eliminating refcount mutations on every `==`, `cmp()`, `hash()`, and
  `format!()`. Micro-benchmarked **40–60% faster** on `eq`/`cmp` for strings,
  lists, and maps; **39.9% faster** total across the benchmark suite.
- **VM arithmetic and comparison functions use `view_ref()`.** `vm_add`,
  `vm_sub`, `vm_mul`, `vm_div`, `vm_eq`, `vm_lt` (the handlers for every
  `ADD`/`SUB`/`MUL`/`DIV`/`EQ`/`LT`/`GT`/`LE`/`GE` opcode) and the stdlib
  `comparison.rs`, `arithmetic.rs`, `predicates.rs`, `math.rs`, `map.rs`, and
  `list.rs` modules were migrated from `view()` to `view_ref()`, eliminating
  refcount churn on numeric and collection operations.
- **`filter` no longer double-clones passing items.** Each item that passed the
  predicate was cloned twice (once for the predicate call, once for the result
  vector). Now cloned once and reused for both.
- **Optimizer `extend_shadowed` avoids allocation when nothing is shadowed.**
  The function previously called `current.to_vec()` on every `let`/`let*`/
  `letrec`/`lambda`/`do`/`try` form, even when none of the new names were
  foldable builtins (the common case). Now returns `Cow::Borrowed` when no
  foldable names are added, avoiding the allocation entirely.
- **DAP `serde_json::to_string().unwrap()` replaced with error handling.** Four
  sites in the DAP server (event send, initialized event, `send_response`,
  `send_error`) now log serialization errors to stderr instead of panicking.
  A malformed debug value would have crashed the entire debug session.
- **DAP `decode_percent` off-by-one fixed.** The check `i + 2 < bytes.len()`
  required at least one byte after the two hex digits, so a percent-encoded
  sequence at the very end of a file URI (e.g. `file%20` for a trailing space)
  was not decoded. Fixed to `i + 3 <= bytes.len()`.
- **DAP debug query boilerplate extracted into helpers.** The
  `sync_channel(1)` + `send` + `spawn_blocking` + `recv` pattern duplicated
  6× across `setBreakpoints`, `stackTrace`, `scopes`, `variables`, `evaluate`,
  and `setVariable` is now `send_cmd_and_recv` / `send_cmd_and_recv_result`.
- **Formatter `token_text` returns `Cow<str>` and `token_width` avoids
  allocation.** `token_text` was `-> String`, allocating on every call including
  in `measure_width` where only `.len()` was needed. Now `-> Cow<'_, str>`
  (symbols — the most common token — return `Cow::Borrowed`), with a separate
  `token_width` function that computes the width without allocating.
- **Formatter `format_top_level` O(n²) → single-pass.** When alignment failed
  for a group of N consecutive defines, the code formatted only the first and
  re-scanned the remaining N-1 on the next iteration. Now formats the entire
  group in one pass and advances past it.
- **`Span::contains` and `Span::contains_pos` consolidated.** Three
  near-identical span containment functions duplicated across
  `sema-lsp/helpers.rs` and `sema-lsp/scope.rs` are now methods on `Span` in
  `sema-core`, available to all crates.

### Performance

- **`builtin_index()` cached with `OnceLock`.** The ~11K-line JSON doc index
  was deserialized from scratch on every `,apropos` REPL command. Now parsed
  once and cached; subsequent calls return a `&'static DocIndex` reference.
- **`BuiltinDocs::load()` shares entries via `Rc<DocEntry>`.** Each `DocEntry`
  (with full markdown body, params, examples) was cloned once per alias. Now
  all names for the same entry share a single `Rc<DocEntry>`, eliminating
  hundreds of string clones at LSP startup.
- **`expand_query` O(n²) → O(n) dedup.** The synonym expansion in MCP
  `docs_search` used a linear scan per token for de-duplication. Now uses a
  `HashSet`.

## 1.27.1

### Added

- **Scientific / exponential number literals.** Floats can now be written as
  `<mantissa>e<exponent>` — `6.022e23`, `1.0e19`, `1e-9`, `-2.5E6` (`e`/`E`, optional
  exponent sign, bare-integer mantissa allowed). Out-of-range magnitudes follow
  IEEE-754 (`1e400` → `inf`). An `e`/`E` not followed by (an optional sign and) digits
  is left untouched, so identifiers like `e` and `exp` are never mis-parsed.

### Fixed

- **Breakpoints fire inside async tasks** — in both the **native DAP** (VS Code) and the
  **WASM playground** debuggers. A breakpoint on a line that runs only inside an
  `async`/`async/spawn` task (or via `async/map`/`pool-map`/`async/all`/channels) was
  silently skipped because the scheduler ran every async task step in non-debug mode.
  STOP + CONTINUE and step into/over/out now work at async breakpoints (verified e2e in
  the playground). Known follow-ups: stepping *across* the scheduler into sibling tasks,
  and variable-panel scoping to the paused task's frame at a cooperative stop.
- **stdlib semantic-correctness sweep.** A pass over divergence bugs across the standard
  library: `string/foldcase` and `string-ci=?` now use full **Unicode case folding**
  (`"Straße"` folds to `"strasse"`, so caseless comparison matches `"STRASSE"`) — distinct
  from `string/lower`; plus correctness fixes in equality (`eq`), `shell`, date/time,
  typed arrays, and text helpers, with matching doc updates.

## 1.27.0

### Added

- **Concurrent I/O — blocking leaves now overlap on the scheduler.** Previously
  `async/spawn` could interleave channels and sleeps, but any task that hit network or a
  subprocess froze the single VM thread for the whole round-trip, so spawned I/O ran
  serially. Now `http/*`, `shell`, `llm/embed`, and `llm/complete` / `llm/classify` /
  `llm/extract` **yield to the scheduler** while their work runs on a background runtime
  (via a new cooperative `AwaitIo` yield), so spawning them as tasks makes wall-clock
  approach `max(latency)` instead of `sum(latency)`. Verified live: 4× concurrent
  `llm/complete` ~3.4× faster than serial; 4× `llm/embed` ~13.6×; 5× `shell` 514 ms vs
  2571 ms. Top-level (non-async) calls are unchanged — byte-identical synchronous behavior.
- **`async/pool-map`** — bounded-concurrency fan-out: `(async/pool-map f items n)` maps `f`
  over `items` with at most `n` calls in flight, results in input order. Fan a large batch
  (embeddings, fetches, completions) across a rate-limited resource without launching
  everything at once.
- **`async/map` and `async/spawn-all`** — ergonomic unbounded fan-out. `(async/map f items)`
  is a concurrent `map` (a task per item, results in input order); `(async/spawn-all thunks)`
  spawns a list of zero-arg thunks and awaits them all. Both are the obvious sugar over
  `(async/all (map #(async/spawn …) …))`; reach for `async/pool-map` when you need a cap.
- **Nested-trace propagation across `async/spawn`.** Spans opened inside a spawned task now
  nest under the spawning task's active span and share its trace, so
  `(with-span … (async/map …))` (or any nested async) renders as ONE connected trace tree in
  Jaeger/Phoenix/Langfuse instead of fragmenting into N disconnected single-span traces. A
  top-level spawn (no active span) still starts its own trace, so independent top-level tasks
  stay isolated.
- **True cancellation.** `async/cancel` and `async/timeout` now **abort in-flight I/O** for
  real where the runtime allows: a cancelled/timed-out `http/*` request tears down its
  connection, and a `shell` subprocess is **killed** (`SIGKILL`) instead of running to
  completion in the background. `llm/*` cancellation stays best-effort (the blocking worker
  can't be interrupted mid-call; the result is discarded). `async/timeout` expiry now
  cancels its target task automatically (you no longer need a paired `async/cancel` to free
  its resources).
- **Per-task OpenTelemetry isolation.** Concurrent LLM tasks each carry their own span
  stack + conversation/session/user scope (swapped on every scheduler task-switch), so
  overlapping `llm/embed` / `llm/complete` spans never cross-contaminate.

### Fixed

- **Scheduler no longer reaps still-pending tasks at an outermost exit.** A task spawned in
  one top-level form and awaited in a later one (e.g. a streaming-pipeline collector spawned
  before an `(async/all …)` of the other stages) was being cleared between scheduler runs
  → "async/await: still pending after scheduler run". The reap is now terminal-only.

Docs: [Concurrency → Concurrent I/O](https://sema-lang.com/docs/stdlib/concurrency).

## 1.26.0

### Added

- **Sema-native tracing API.** New `otel/*` builtins + `with-span` / `with-session` macros
  let your *own* Sema code emit first-class spans — not just the auto-instrumented `llm/*` /
  `agent/*` paths. `with-span` / `otel/span` wrap a block in a generic span;
  `otel/set-attribute(s)`, `otel/set-status`, and `otel/event` annotate the innermost active
  span; the typed helpers `otel/llm-span` + `otel/llm-usage`, `otel/tool-span`, and
  `otel/retrieval-span` render a user-built LLM/tool/retrieval step as an LLM/TOOL/RETRIEVER
  span in Phoenix/Traceloop/Langfuse (via the `SEMA_OTEL_COMPAT` layer) with `gen_ai.usage.*`
  accounting identical to the built-ins; `with-session` / `otel/with-session` groups
  non-agent code into Langfuse Sessions/Users. Every form is a no-op when tracing is off and
  never changes a program's return value. Docs: [Tracing & Metrics → Adding your own
  spans](https://sema-lang.com/docs/llm/observability). Test: `crates/sema/tests/otel_native_test.rs`.

## 1.25.0

### Added

- **`llm/stream` now applies resilience at stream-open.** Streaming was bypassing the whole
  dispatch layer; it now runs through **rate-limiting** and **provider fallback** before the
  first token (a primary that fails to *open* the stream fails over to the next; once a token
  is delivered, a mid-stream failure surfaces and keeps the partial — failing over would
  re-emit it). Budgets can gate streams with `llm/with-budget {... :on-stream :pre-gate}`
  (off by default). The cache and mid-stream retry still don't apply to streams (use
  [cassettes](https://sema-lang.com/docs/llm/cassettes) for deterministic stream replay).
  Verified live (OpenAI bad-model → fail over to Anthropic mid-`llm/stream`).
- **Per-call `:timeout` (ms)** on `llm/complete` / `llm/chat` / `llm/send`. The option
  now reaches the HTTP layer as a per-request reqwest timeout for the network providers
  (Anthropic / OpenAI / Gemini) — previously parsed but ignored. (Local Ollama is excluded;
  streaming calls aren't capped, since a wall-clock timeout would kill a long legitimate stream.)

### Fixed

- **OpenAI streaming dropped tool calls.** `stream_complete` returned an empty `tool_calls`,
  discarding tool-call deltas — streaming agents on OpenAI were broken. It now accumulates the
  index-keyed `id` / `function.name` / `function.arguments` fragments and assembles them into
  the final response (verified live against the OpenAI API).
- **Gemini silent empty output.** A thinking model with a small `:max-tokens` could spend the
  whole budget reasoning and return an empty string with `finishReason: MAX_TOKENS` (exit 0,
  no signal). It now raises an actionable error telling you to raise `:max-tokens` / lower
  `:reasoning-effort` (verified live; normal calls unaffected).

## 1.24.0

### Added

- **Stdlib ergonomics — routine text/list/number helpers.** Added seven builtins that
  everyday code kept hand-rolling: `math/round-to` (round to N decimals) and
  `math/format-fixed` (fixed-decimal display string); `string/lines` (split on line
  endings, Clojure `split-lines` semantics); `list/contains?` (boolean membership, vs
  `member`'s Scheme tail), `list/nth-or` (safe indexed access with a default), and
  `list/take-last` / `list/drop-last` (tail counterparts to `take`/`drop`). The RAG
  example now leans entirely on stdlib (`list/chunk`, `flat-map`, `string/take`,
  `math/round-to`) instead of local helpers.

### Changed

- **Eval test macros emit one test per case.** With the tree-walker retired, `eval_str`
  and `eval_str_compiled` are the same path, so `eval_tests!` / `eval_error_tests!` no
  longer generate redundant `_tw` + `_vm` pairs — halving the eval test count with no
  loss of coverage.

- **Reranking + a full RAG pipeline.** New `llm/rerank` cross-encoder reranking over
  Cohere / Jina / Voyage (the same key already used for embeddings) — `(llm/rerank query
  documents {:top-k 5 :model "..." :provider :cohere})` returns `{:index :score :document}`
  maps, highest relevance first. This completes the retrieve-many → rerank-to-a-few RAG
  recipe with `llm/embed` + `vector-store/*` + `llm/complete`. The vector-store search and
  rerank steps emit OpenInference `RETRIEVER` / `RERANKER` spans (`retrieval.documents.*`,
  `reranker.*`) so a full RAG trace renders natively in Phoenix/Arize. New worked example
  `examples/llm/rag-docs-search.sema` (indexes Sema's own docs; `make rag-demo`), a
  [RAG guide](https://sema-lang.com/docs/llm/rag), and a FakeProvider regression test.

- **OpenTelemetry tags, metadata & streaming time-to-first-token (compat layer).** With a
  `SEMA_OTEL_COMPAT` mode on, every LLM span is now auto-tagged with
  `operation:`/`provider:`/`model:` (+ `cache-hit`), and you can pass `:tags` (a list) and
  `:metadata` (a map) to `llm/complete`, `llm/chat`, `llm/stream`, and `agent/run` — tags
  merge with the auto-tags, metadata fans out to each backend's native field
  (`langfuse.trace.metadata.*`, `langsmith.metadata.*`, `traceloop.association.properties.*`,
  `braintrust.metadata`). Streamed calls record **time-to-first-token**
  (`sema.gen_ai.server.time_to_first_token` always-on; Langfuse `completion_start_time` +
  Traceloop `gen_ai.is_streaming` under compat) — a signal almost no other emitter
  reports. LangSmith now also gets its own `langsmith.trace.session_id`, and
  Langfuse a `langfuse.release` from `SEMA_OTEL_RELEASE`. Verified end-to-end against a live
  OTel Collector (HTTP + gRPC) and Jaeger with real provider calls; regression test in
  `crates/sema/tests/otel_tags_test.rs`.
- **OpenTelemetry per-direction cost split & embedding detail (OpenInference compat).** LLM
  spans now also carry `llm.cost.prompt` / `llm.cost.completion` next to `llm.cost.total`
  (so Phoenix/Arize show the prompt-vs-completion cost breakdown), and embeddings spans
  carry `embedding.model_name` plus (content-gated, capped) `embedding.embeddings.{i}.embedding.text`.

### Documentation

- **Website docs audit + reference coverage.** Documented the nine new builtins
  (`math/round-to`, `math/format-fixed`, `string/lines`, `list/contains?`, `list/nth-or`,
  `list/take-last`, `list/drop-last`, `io/read-line`, `io/eof?`) on their stdlib pages,
  added the OTel cost-split/embedding-detail attributes to the compat doc, and gave the
  RAG/rerank guide a depth pass (score semantics, top-k, cost/scaling, error handling,
  observability). Fixed copy-paste examples that didn't run: `shell` returns a map
  (`:stdout`/`:stderr`/`:exit-code`), the web-server demo's streaming/summarize/extract
  handlers (`llm/stream`, `llm/complete`, and `llm/extract`'s schema-first argument order).

## 1.23.0

### Added

- **LLM cassettes — record/replay for deterministic, keyless testing & demos.** A new
  `sema-llm::cassette` layer records real LLM responses to an NDJSON tape once, then
  replays them deterministically forever — no API key, no network. `llm/complete`,
  `llm/chat`, `llm/extract`, **agent loops** (`agent/run`, each turn keyed
  independently), **streaming** (`llm/stream`, the chunk sequence is recorded and
  replayed in order) and **embeddings** (`llm/embed`, vectors recorded and replayed)
  are all covered. Modes
  `:auto` / `:replay` / `:record`; a `:replay` miss is a hard error that surfaces
  prompt drift. Surface: `(llm/with-cassette path opts thunk)`,
  `llm/cassette-load`/`-save`/`-eject`, and `SEMA_LLM_CASSETTE` /
  `SEMA_LLM_CASSETTE_MODE` for CI. Folds with the rest of the runtime: it sits below
  the OpenTelemetry span + response cache + cost accounting and above the provider, so
  a replay still emits its `chat` span and reports its **recorded** usage (distinct
  from a cache hit's zero usage), and `with-cassette` disables the response cache for
  its scope. The tape stores only the response keyed by a request hash — no prompt
  text, key, or header touches disk (redaction by construction). Docs:
  `website/docs/llm/cassettes.md`.

### CI

- **Publish-list guard.** `scripts/check-publish-list.sh` (run in the release
  `verify` gate + `make check-publish-list`) fails if a publishable workspace crate is
  missing from `publish.yml`'s order — preventing the half-published release that hit
  1.22.0 when the new `sema-otel` crate wasn't in the list.
- The two publishes now share a single `verify` gate (was one full suite per
  registry), CI uses `Swatinem/rust-cache`, and the per-crate publish sleeps are
  trimmed (cargo already waits for index propagation).

## 1.22.0

### Added

- **OpenTelemetry observability (opt-in, GenAI semantic conventions).** A new
  `sema-otel` crate emits standards-compliant traces + metrics for every LLM/agent
  run, exportable to any OTLP backend (Jaeger/Langfuse/Datadog/Grafana/Honeycomb/
  Phoenix) or a JSONL file — consumed natively by `gen_ai.*`-aware tools. **Off by
  default and zero-cost when off**; a down/slow collector can never block, add latency,
  or crash a script (thread-based batch processor, bounded queue, drop-on-full, bounded
  flush+shutdown). Coverage: one `chat {model}` CLIENT span per non-streaming
  completion (provider, request/response model, input/output + cache tokens, finish
  reason, `gen_ai.usage.cost_usd`, `gen_ai.cache.hit` on cache hits); `embeddings`
  spans; the full `invoke_agent → (chat, execute_tool {name}, chat)` agent tree;
  per-HTTP-retry child spans; a streaming-call span; and a notebook "Run All" trace
  (one root, one child per cell). Two GenAI metric histograms
  (`gen_ai.client.token.usage`, `gen_ai.client.operation.duration`). Prompt/response
  **content capture is OFF by default** (opt in via
  `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true`). New Sema builtins
  `(otel/span name thunk)` and `(otel/event name attrs-map)`. Enabled via standard
  `OTEL_*` env vars or `SEMA_OTEL_FILE`; both OTLP transports (HTTP + gRPC) compiled
  in. Embedded hosts keep ownership: Sema never installs a global provider on its own
  and nests under the host's current span. wasm builds compile the facade out to a
  no-op. Docs: `website/docs/llm/observability.md`.
  - **Production hardening (post-MVP):** gRPC OTLP export now actually works (was a
    latent no-op — the tonic exporter ran on the static async runtime); spans/metrics
    carry `gen_ai.conversation.id` plus `session.id` / `user.id` so multi-turn runs
    group into **Langfuse Sessions** (`:conversation-id` / `:session-id` / `:user-id`
    options on `agent/run`, `llm/chat`, `llm/complete`); message content is captured in
    the structured GenAI JSON shape; streaming + embeddings spans now record errors;
    `gen_ai.output.type` is emitted; and the instrumentation scope + Resource are
    enriched (schema URL, service version, runtime). Verified live against a
    self-hosted Langfuse via an OTel Collector (HTTP + gRPC).

- **Backend compatibility layer for LLM-observability tools (`SEMA_OTEL_COMPAT`).**
  Sema always emits the standard `gen_ai.*` GenAI conventions; setting
  `SEMA_OTEL_COMPAT` to one or more *compatibility modes* makes it *also* write a
  tool's own attribute names, so backends that key off their own namespace light up
  fully. Modes: `openinference` (Arize Phoenix / Arize AX), `traceloop` /
  `openllmetry`, `langsmith`, `langfuse`, `braintrust`, and `all`. Purely additive
  (the standard attributes are always present), content-gated detail respects the
  capture opt-in, and spans are typed per tool (`LLM`/`TOOL`/`AGENT`/`EMBEDDING`,
  etc.). Verified live against Phoenix (gRPC + HTTP) and Langfuse. Docs:
  `website/docs/llm/otel-compat.md`, with a fact-checked survey (against each tool's
  own current docs) of which backends accept an OTLP push, which need a mode, and
  which can't receive traces at all.

- **Prompt-cache token reporting across providers.** `llm/last-usage` and `llm/session-usage` now expose `:cache-read-tokens` and `:cache-creation-tokens`, surfacing how many input tokens were served from (or written to) the provider's prompt cache. Wired through every first-party provider for both non-streaming and streaming responses: OpenAI/OpenAI-compatible (`prompt_tokens_details.cached_tokens` — implicit cache), Gemini (`cachedContentTokenCount` — implicit cache on 2.5+), and Anthropic (`cache_read_input_tokens` / `cache_creation_input_tokens`, reported separately from input tokens). Session counters accumulate cache tokens; custom Sema-defined providers can report them via `:cache-read-tokens` / `:cache-creation-tokens` in their usage map. Verified live (OpenAI and Gemini implicit cache reads observed on repeated long prefixes) and with a deterministic FakeProvider regression test. Cached reads are reported for visibility but not yet discounted in `:cost-usd`.

### Changed

- **Unified `sema-llm` onto the canonical evaluator callback.** Tool handlers,
  Lisp-defined provider `:complete` functions, streaming/agent callbacks, and
  `with-*` thunks now run through `sema_core::call_callback` →
  `sema_eval::call_value` (the VM's nested-closure path) instead of a redundant
  hand-rolled application routine. This removes the bespoke `EVAL_FN` / `call_value_fn`
  / `simple_eval` path, so `set!`, captured upvalues, and async/yield *inside* a tool
  handler or callback now share the same VM semantics as standard-library
  higher-order functions. No user-facing API change.

### Docs

- New **[Glossary](https://sema-lang.com/docs/internals/glossary.html)** (178 terms)
  with explicit multi-meaning entries for overloaded words (token, span, agent, tool,
  provider, chunk, atom, …).
- Observability docs gain an **Authentication headers** section (the
  `OTEL_EXPORTER_OTLP_HEADERS` format and per-backend examples), and the architecture
  overview is refreshed (15 crates incl. `sema-otel`; the circular-dependency framing
  corrected).

## 1.21.2

Bugfix + release-process hardening.

### Fixed

- **Special-form names are bindable again.** A change in 1.20.4 reserved special-form names (`if`, `fn`, `let`, `and`, `message`, …) and rejected binding *any* of them — but that also rejected correct value-position use, like a function parameter named `message` or a variable named `fn`, because the scope-free lowerer can't distinguish value use from operator use. It broke real code (5 bundled examples) and slipped a CI regression past four releases. The reservation is removed: special-form names shadow correctly in value position again. In operator/head position the special form still wins (a documented, accepted footgun — `docs/limitations.md` #36); the proper fix (full lexical shadowing) is future work.

### CI / release process

- **Publishing now requires the test suite to pass.** The crates.io and npm publish workflows triggered on a version tag with no dependency on CI, so a red test suite never blocked a release — which is how the reserved-name regression shipped. They now gate on a reusable `verify` workflow that runs the full CI-equivalent suite (fmt, clippy, doc check, `cargo test`, example + bytecode smoke tests) before any publish. The local release runbook was updated to run the example/bytecode smoke tests too (plain `cargo test` skips them).

## 1.21.1

Bugfix. Found by a live stress test of the resilience features (Ollama-down →
Mistral fallback, caching, and budgets).

### Fixed

- **Cache hits double-charged cost and burned budget.** A cached response (`llm/with-cache`) makes no provider call — no tokens are consumed and no money is spent — but its stored token usage was still run through `track_usage`, so `llm/session-usage` cost and `llm/with-budget` spend incremented on every cache hit (e.g. a repeated call reported 2× the cost, and cache hits could trip a budget). Cache hits now report zero usage, so cost/budget reflect actual spend. Verified live (cost unchanged across identical calls; a budget that allows one real call is not tripped by subsequent cache hits) and with a deterministic regression test. Provider fallback and budget enforcement were verified correct and unchanged.

## 1.21.0

LLM/agentic bulletproofing. A multi-agent audit (see `docs/plans/archive/2026-06-21-llm-agentic-audit.md`)
found the headline agent loop broken on OpenAI-family providers and several
robustness gaps; this release fixes them, hardens resilience, and adds
cross-provider reasoning control — all verified live against OpenAI, Anthropic,
and Gemini plus a new keyless deterministic test harness.

### Fixed

- **Agent tool loop was broken on OpenAI-family providers.** Tool results were sent as plain `[Tool result for X]: ...` user text with no `tool_call_id`, and the assistant's `tool_calls` were never echoed — so OpenAI/Ollama models re-called the tool until max-turns and returned an empty response (Anthropic happened to tolerate it). The loop now echoes the assistant `tool_calls` turn and sends correlated tool-result messages, translated to each provider's native shape (OpenAI/Ollama `tool_call_id`, Anthropic `tool_use`/`tool_result`, Gemini `functionCall`/`functionResponse`). Live-verified end-to-end on all three families.
- **gpt-5 / o-series models were entirely uncallable.** They reject the legacy `max_tokens` parameter; the OpenAI serializer now sends `max_completion_tokens` on the official OpenAI/Azure endpoints (compatibility endpoints keep `max_tokens`).
- **Anthropic extended thinking failed to decode.** `thinking` / `redacted_thinking` response blocks caused a hard "error decoding response body"; they're now tolerated.
- **Documentation accuracy:** homepage no longer claims a runtime tree-walker (retired; the VM is the sole evaluator) and the `llm/classify` example matches the real signature; README describes pricing as a bundled models.dev snapshot rather than live "dynamic pricing".

### Added

- **Cross-provider `:reasoning-effort`.** One portable option (`:minimal` `:low` `:medium` `:high` `:none` `:xhigh`) on `llm/complete`, `llm/chat`, and `agent/run`, mapped to each provider's native control: OpenAI `reasoning_effort`, Anthropic extended thinking (budget tokens, with the required `max_tokens`/`temperature` adjustments), Gemini `thinkingConfig`. Unsupported providers/models ignore it. See `docs/llm/completion.md`.
- **Recoverable tool errors + argument validation in the agent loop.** A tool that throws, isn't found, or is called with schema-invalid arguments no longer aborts `agent/run` — the error is fed back so the model self-corrects (bounded by `:max-turns` and a 5-consecutive-error cap). Model-supplied args are validated against the `deftool` parameter schema before the handler runs.
- **Keyless deterministic LLM test harness** (`FakeProvider`) so the LLM/agent paths — including the tool-result protocol, retries, and reasoning mappings — are covered in CI without API keys.

### Improved

- **Resilience now matches the docs.** Network retry covers transient 5xx and network/timeout errors (not just 429) with capped exponential backoff + jitter; 429 honors the server `retry-after`. Non-retryable 4xx fail fast.
- **OpenAI compatibility hardening.** Azure OpenAI endpoints are detected for the gpt-5 parameter conventions, and a self-healing backstop learns per-model when a custom `temperature` is rejected (gpt-5.0 / o-series) and retries without it — so portable code keeps working. Streaming's bypass of cache/budget/fallback is now documented honestly (`docs/llm/resilience.md`).

## 1.20.4

Diagnostics release. Closes a special-form shadowing footgun and adds actionable hints for the most common cross-dialect mistakes.

### Fixed

- **Binding a special-form name silently mis-shadowed in operator position.** Because the bytecode lowerer is scope-free, a local binding whose name collides with a special form (`if`, `fn`, `let`, `and`, `cond`, `define`, `match`, …) could not override that form when used as the head of a call — the special form silently won, so `(let ((and (fn (a b) (* a b)))) (and 3 4))` returned `4` (the `and` special form), not `12`. Special-form names are now **reserved identifiers**: binding one in a `let`/`let*`/`letrec` binding, a `fn`/`lambda`/`defun`/`define` parameter, or a `define`/`defun`/named-`let` name is rejected at the bind site with a clear error (`cannot bind reserved special-form name '...'`). Regular names — including builtin *functions* like `list`/`map`/`filter` — still shadow freely. Matches the Common Lisp / Clojure model; see ADR #65 and `docs/limitations.md` #36.

### Improved

- **Actionable hints for common cross-dialect mistakes.** Type errors now redirect rather than just restating the expected type: `(+ 1 "x")` (mixing strings with other types) suggests `(str a b ...)`; `(get [1 2 3] 1)` / `(contains? [1 2 3] 1)` (Clojure-style vector indexing) suggest `(nth coll i)`; `(nth 1 coll)` (swapped arguments) explains that the order is `(nth collection index)`. Hints are added to both the VM intrinsic paths and the first-class stdlib functions.

## 1.20.3

Bugfix release. Three correctness fixes surfaced by a multi-agent bug-hunt across subsystems the grammar fuzzer can't structurally reach.

### Fixed

- **`get-in` conflated a present `nil` value with a missing key.** `(get-in {:a nil} [:a] "default")` returned `"default"` instead of `nil`, and `(get-in nil [] "default")` returned `"default"` instead of the root `nil`. `get-in` now distinguishes a key that is present (even with a `nil` value) from a missing key, and an empty path returns the root collection (Clojure semantics).
- **IEEE 754 special floats didn't round-trip through the reader.** The printer emits `inf` / `-inf` / `NaN`, but the reader parsed those back as *symbols*, so `(read (str (/ 1.0 0.0)))` was a symbol, not a float. The reader now recognizes `inf` / `-inf` / `NaN` (and common spellings like `+inf`, `Infinity`, `nan`) as float literals.
- **Readable string printing didn't escape special characters.** Strings containing `"`, `\`, newlines, tabs, or carriage returns printed inside a container (or via `str` in readable position) were emitted unescaped, so `(read (str (list "a\nb")))` didn't reproduce the original. The readable form now escapes `\\ \" \n \t \r`; the reader already parsed these back. Bare strings printed via `display`/`println`/`str` use a separate raw path and are unchanged.

## 1.20.2

Bugfix release. Fixes silent integer corruption in the VM's inline add/subtract, found by the grammar fuzzer's new metamorphic oracle.

### Fixed

- **Silent integer corruption: inline `+`/`-` truncated results past ±2⁴⁴ (~17.5 trillion).** The branchless small-int fast paths for the 2-argument inline `ADD_INT`/`SUB_INT` opcodes did raw-bit arithmetic and masked the result to the 45-bit NaN-box payload with no overflow check, so any runtime add or subtract whose result crossed the small-int boundary was silently wrapped/truncated — e.g. `(let ((a 9000000000000)) (+ a a))` returned `-17184372088832` instead of `18000000000000`. They now sign-extend to `i64` and build the result through `Value::int`, which promotes to a boxed integer on overflow (matching `MUL_INT`, which was already correct). Small ints stay unboxed immediates; literal operands were unaffected (constant-folded at compile time), which is why it went unnoticed. Found by the in-language grammar fuzzer's metamorphic distributivity law (`a*(b+c) == a*b + a*c`).

## 1.20.1

Bugfix release. Fixes a VM crash on valid code, found by a new in-language grammar fuzzer.

### Fixed

- **VM crash: a throwing `try`/`catch` as a non-first binding in a parallel `let` corrupted the operand stack.** `(let ((a 1) (b (try (throw 1) (catch e 2)))) b)` aborted the process instead of returning `2`. `compile_let` pushed all binding inits onto the operand stack without updating `stack_height`, so an exception handler inside a later init restored the stack *below* the earlier already-pushed inits, and subsequent local-slot access went out of bounds. Fixed by tracking `stack_height` across the init pushes/stores (the way call-argument compilation already does). `let*`, `letrec`, and calls were unaffected.

### Added

- **Grammar-based fuzzer written in Sema** (`fuzz/grammar-fuzz.sema`, `make fuzz-grammar`). Generates well-typed, closed programs over int/bool/float/string/list/vector/map and checks two oracles — printer⇄reader round-trip and a differential compiler/VM value oracle (expected computed bottom-up while generating) — plus crash detection, all reproducible from a single integer seed. This is what found the `try`/`let` crash above; the VM then ran 715k generated programs (depths 4–9) clean. Documented at `docs/internals/fuzzing`.

## 1.20.0

Tooling and ergonomics release. `match` is now exhaustive-by-default (raises on no-match, with a new lenient `match*`), the LSP gains range formatting, the debugger gains conditional and exception breakpoints, lowering is faster, and the numeric domain policy is now documented. One behavior change to be aware of — see **Changed**.

### Changed

- **`match` now raises on no-match (breaking).** `(match …)` with no matching clause previously returned `nil` silently — a non-exhaustive match is almost always a bug, and the silent `nil` masked it. It now raises `match: no clause matched value: …` (a catchable `:eval` error). Add a catch-all `(_ …)` clause, or use the new `match*` when "no match" is a legitimate outcome.

### Added

- **`match*`** — the lenient counterpart to `match`: returns `nil` when no clause matches (the old `match` behavior), for lookup-style use where a miss is normal.
- **LSP range formatting** (`textDocument/rangeFormatting`). The server now advertises `documentRangeFormattingProvider` and formats a selection by expanding it to the smallest set of *whole* top-level forms it overlaps, formatting those through `sema-fmt`, and returning edits scoped to that span. Formatting partial sub-expressions in a Lisp is unsafe, so a selection that touches no complete form is a no-op.
- **DAP conditional breakpoints and an uncaught-exception breakpoint.** `supportsConditionalBreakpoints` is now on: a breakpoint's `condition` is evaluated (in the stopped frame, via the existing evaluate path) and a pure breakpoint stop only fires when it's truthy; a bad condition fails open so it surfaces. An `uncaught` exception filter (`setExceptionBreakpoints`) stops on errors that escape to the top level, with `exceptionInfo` reporting the message. (At an uncaught stop the VM has already unwound, so stack/scopes there are best-effort — the message is the load-bearing info.)

### Documentation

- **Numeric domain & error policy is now documented** (ADR #64, `stdlib/math.md`). No behavior change — the existing rule is ratified: integer division/modulo by zero raises (integers have no `inf`/`NaN`), while all floating-point operations follow IEEE 754 (`sqrt -1` → `NaN`, `1.0/0` → `inf`, `log 0` → `-inf`, …). Integer overflow wraps (no bignums yet).

### Performance

- **Special-form lookup cache in the bytecode lowerer.** `lower_list` previously checked every list form against ~40 special-form names, each check re-interning the name (a thread-local `RefCell` borrow + hashbrown lookup per name per form). It now does a single lookup into a per-thread `HashMap<Spur, SpecialForm>` and matches on the resulting enum. Measured **~1.2× faster lowering** on a 10k-form file (88.6 ms → 73.6 ms); emitted bytecode is byte-identical. (Per-thread, not global, because the interner is thread-local.)

## 1.19.2

Performance release. No language or behavior changes — purely faster, fully backward compatible. The headline is **profile-guided optimization** of the distributed binaries.

### Performance

- **PGO'd release binaries.** The cargo-dist GitHub-release binaries and Homebrew bottle are now built with profile-guided optimization (instrument → train on the benchmark suite + a 1BRC sample → rebuild). Measured **~25–29% faster on the 1BRC workload** and **−11% to −40% across the compute benchmarks** (higher-order-fold −40%, tak −32%, deriv/hashmap −22%). Wired into CI via dist's `github-build-setup` on native runners; it falls back to a plain build on cross-compiled targets and is fail-safe (a PGO failure never fails the release). Run it yourself with `make build-pgo`. Note: `cargo install` builds get fat LTO but not PGO (PGO needs the training step).
- **Fat LTO** for release/dist profiles (`lto = "fat"`): measured 3–9% on its own, independent of PGO.
- **Inline string opcodes.** `string-length`, `string-ref`, and `string-append` (2-arg) now compile to dedicated VM opcodes instead of routing through the generic `CallGlobal` → hash-lookup → native-fn path. Semantics are identical (char-indexed, same errors, redefinition still falls back); a win for code that uses them in hot loops.
- **`#[inline(always)]`** added to the `type_name`/`as_str` value accessors used in the VM dispatch loop.

Bytecode is unchanged at `format_version` 4 (the new opcodes are additive and single-byte); `.semac` files remain version-pinned as before.

## 1.19.1

Dependency-hygiene patch release. No functional changes — this exists so the cargo-dist GitHub-release binaries and the Homebrew bottle (which build from the committed `Cargo.lock`, unlike `cargo install`, which re-resolves) embed the security-patched `tar` crate.

### Fixed

- **`tar` bumped 0.4.45 → 0.4.46** (RUSTSEC / GHSA-3pv8-6f4r-ffg2, PAX-header desync, medium severity). Used by the `sema build` standalone-executable archive path. `cargo install` users already resolved the patched version via `tar = "0.4"`; this pins it into the distributed binaries and Homebrew.
- **`esbuild` bumped 0.28.0 → 0.28.1** in the playground and `ui` dev toolchains (GHSA-g7r4-m6w7-qqqr, dev-server file read on Windows, low severity, dev-only — we use esbuild for bundling, not serving).

## 1.19.0

Real `async/sleep` in the browser playground, plus cancellation and a revived runaway-loop guard. The WASM playground now runs evaluation on a dedicated Web Worker that blocks on `Atomics.wait`, so `async/sleep` paces in real wall-clock time while the page stays responsive — and a Stop button can cancel a running program. Also fixes debugging async programs in the playground, and stops shipping the internal `sema-docs` binary via Homebrew.

### Added

- **Cancellation / interrupt API.** `sema_core::set_interrupt_callback(fn() -> bool)` / `check_interrupt()` let a host abort a running evaluation; the VM polls it at loop back-edges and the async scheduler checks it between task steps (clearing pending tasks on cancel). New `set_blocking_sleep_callback` / `blocking_sleep_ms` let a host supply real wall-clock pacing for `async/sleep` (the playground worker uses `Atomics.wait`; native uses `std::thread::sleep`; the default in WASM is an instant virtual-clock advance).
- **Web Worker eval path in the playground** (real `async/sleep`, responsive UI, a working Stop button, synchronous-XHR HTTP, and **live-streamed `println` output** so a long-running/sleeping program shows output as it happens instead of all at once at the end). Active when the page is cross-origin isolated; opt out with `?no-worker`. Internal/playground-only (`sema-wasm` is not published to crates.io), but the supporting `sema-core`/`sema-vm` hooks above are part of the public API.

### Fixed

- **Runaway loops are bounded again.** `eval_step_limit`/`eval_steps` were dead leftovers from the retired tree-walker and were never checked by the VM, so an embedder that set a step limit got no protection (and the playground's 10M-step "guard" was inert — a tight infinite loop could hang). The VM now enforces the step limit at loop back-edges and tail-call transitions, via a single guard that also honors the wall-clock deadline and cancellation. A/B-benchmarked (tak): no measurable overhead.
- **`async/timeout 0` no longer trips before synchronously-ready work runs** — it only fires once the virtual clock actually reaches the deadline with the task still pending.
- **Debugging async programs in the playground no longer errors** with "async/spawn: no async scheduler registered." The WASM `debugStart` path now initializes the async scheduler, like the normal eval path and the native DAP server.
- **`sema-docs` is no longer shipped as a binary** via cargo-dist / Homebrew (`[package.metadata.dist] dist = false`). It is an internal doc-generation tool (`make docs`); the auto-generated Homebrew formula now installs only the `sema` binary. (`dist plan` confirms a single `[bin] sema` per artifact.)
- **CI: dropped stale tree-walker smoke steps** (`make examples-vm` was removed) and skipped the LLM-provider example in the deterministic example smoke run.
- **No more `profile package spec 'sema-wasm' ... did not match any packages` warning** on `cargo install`/`cargo build -p sema`. The wasm size optimization (`opt-level = "s"`) moved out of the workspace `[profile.release.package.sema-wasm]` (which warned for any build graph not containing `sema-wasm`) and is now injected only during the wasm build via `wasm-pack ... -- --config` in the Makefile. The playground wasm size is unchanged (~3.18 MB).

### Changed

- **Playground developer experience:** the build emits sourcemaps, and `make playground-dev` generates a Chrome DevTools Automatic Workspace descriptor (`/.well-known/appspecific/com.chrome.devtools.json`) for edit-to-disk against the real source.

## 1.18.0

Tree-walker retirement release. The legacy tree-walking interpreter is gone — the bytecode VM is now Sema's sole evaluator across every entry point (CLI, REPL, embedding API, `eval`, `import`/`load`, macros, async). Ships with refreshed default LLM models, an embedded models.dev pricing snapshot, a hardened standalone-binary build path, dependency bumps, an async example suite, and a runnable Rust embedding example. The VM/tree-walker switcher is removed from the playground.

### Removed

- **The tree-walking interpreter has been retired — the bytecode VM is now Sema's sole evaluator.** Every entry point (the CLI, the REPL, the embedding API, `eval`, `import`/`load`, macros, async/await) compiles to bytecode and runs on the VM. Macro expansion, `import`/`load` (with full module isolation), `(eval …)`, record types, and `deftool`/`defagent` are all VM-native. The `--tw` and `--vm` CLI flags are **removed** (the VM has been the default since v1.14; `--vm` was redundant and `--tw` selected the now-deleted backend). The dead evaluator source (~2,180 lines: `eval_value`/`eval_step`/trampoline/`apply_lambda` and all tree-walker special-form handlers) and the internal backend-selection flag are gone. Behavior change for embedders: all eval entry points now run in the global env (top-level `define`s persist across calls) — use a fresh `Interpreter` for isolation. Known follow-up (see `docs/deferred.md`): the VM does not yet emit stack traces on runtime errors (VM-1).
- **The VM/tree-walker engine switcher is gone from the playground.** With the tree-walker retired there is only one evaluator, so the "Tree / VM" toggle was removed from the playground UI; all code runs on the bytecode VM.

### Added

- **Async example suite.** New runnable examples in `examples/` showcase the cooperative scheduler and channels under load: `async-fan-out`, `async-worker-pool`, `async-race-timeout`, `async-pipeline`, and `async-stress` (hundreds of concurrent tasks + channel fan-in).
- **Rust embedding example + expanded embedding tests.** `cargo run -p sema-lang --example embedding` walks the full embedding surface (eval, persistent defines, prelude macros, `register_fn`, `preload_module` with export restriction, async/await, builder toggles, error handling). The embedding API test suite grew from 4 to 14 tests, covering `register_fn` (including use as a higher-order-function callback and error propagation), `eval(&Value)`, global-env injection, `without_stdlib`/`without_llm` builders, `load_file`, and `async/all` + channels.
- **Per-provider model overrides in `llm/with-fallback` chains.** Chain entries may now be `[provider model]` pairs or `{:provider :model}` maps in addition to bare provider keywords, so a single fallback chain can target a different model per provider (e.g. Opus on Anthropic, GPT-5.5 on OpenAI). A per-provider override wins over any `:model` pinned in the call body, and each provider always receives a model id valid for itself. Bare keywords continue to use the provider's configured default. See the [resilience docs](https://sema-lang.com/docs/llm/resilience.html).
- **Provider-aware cost lookup.** `pricing::model_pricing_for(provider, model)` / `calculate_cost_for(provider, usage)` resolve the price for a model *as served by a specific provider*, so a reseller/gateway listing the same model id at a different rate is priced correctly. Cost tracking now uses the provider that actually served each `llm/complete`/`llm/chat` response; unknown providers fall back to the canonical first-party price.

### Changed

- **`(type (lambda …))` now reports `:lambda`, not `:native-fn`.** VM closures are wrapped as native-fn fallbacks internally; a marker on the wrapper now lets `type`/`type_name` report user functions as `:lambda` (closes deferred item VM-2).
- **Dependency bumps:** `hashbrown` 0.17, `lopdf` 0.41, `reedline` 0.48, `libsui` 0.15, `toml` 1.1, `toml_edit` 0.25, `zip` 8, `rusqlite` 0.40 (`sha2`/`hmac` held at 0.10/0.12 — `digest` 0.11 drops the `LowerHex` impl the hex-encoding paths rely on).
- **Default chat models bumped to current flagships across all providers.** When you don't pass `:default-model` (or pin a `:model`), each provider now defaults to: Anthropic `claude-sonnet-4-6` (was `claude-sonnet-4-5-20250929`), OpenAI `gpt-5.5` (was `gpt-4o`, which is being deprecated), Gemini `gemini-3.5-flash` (was `gemini-2.0-flash`), xAI `grok-4.3` (was `grok-3-mini-fast`), Mistral `mistral-large-latest` (was `mistral-small-latest`), Moonshot `kimi-k2.6` (was `moonshot-v1-8k`), and Ollama `gemma4` (was `qwen3:8b` — Gemma is fast and pragmatic to run locally, even on a Mac). Groq stays on `llama-3.3-70b-versatile` (still current). Override any of these per provider with `:default-model`, globally via `SEMA_CHAT_MODEL`, or per call with `:model`. See the [default models table](https://sema-lang.com/docs/llm/providers.html#default-models).
- **LLM pricing now comes from an embedded [models.dev](https://models.dev) snapshot instead of a runtime fetch from llm-prices.com.** A models.dev-derived snapshot (`crates/sema-llm/src/pricing-data.json`, MIT-licensed data, 2,400+ priced models) is vendored and embedded at build time; refresh it with `make update-pricing` and ship the diff in a patch release. This replaces both the stale hand-maintained hardcoded price table (which had drifted to 2025-01 and priced none of the current flagships) and the runtime fetch + disk cache against a third-party endpoint we don't control. In a freshness/accuracy bake-off against llm-prices.com and LiteLLM, models.dev was the only source correct on all current flagships (gpt-5.5, claude-sonnet-4-6/opus-4-8, gemini-3.5-flash, grok-4.3, mistral-large-latest, kimi-k2.6) and the only one carrying the newest launches. `llm/pricing-status` now reports `"embedded"` with the snapshot's `updated-at` date.
- **Dev/test builds now compile with `debug = "line-tables-only"` (`[profile.dev]` in the workspace `Cargo.toml`).** Debug and test builds previously used Cargo's default `debug = 2` (full variable-level debug info), which made each integration-test binary ~84 MB. With ~12 crates, many test targets (`integration_test`, `dual_eval_test`, `vm_async_test`, `vm_integration_test`, the `zz_probe*` files, …), and Cargo never garbage-collecting stale fingerprint binaries, `target/debug` had ballooned to ~39 GB (175+ binaries over 40 MB, plus an 18 GB incremental cache). Dropping to line-tables-only keeps panic backtraces with file:line intact while cutting per-binary size to roughly a third; the only thing given up is variable-level inspection when stepping the *Rust* interpreter under `lldb` in a plain debug build. **Profiling and benchmarking are unaffected**: `make bench*`/`make bench-1m/10m/100m` build under `[profile.release]`, and `make profile`/`profile-vm` build under `[profile.release-with-debug]` (`debug = true`, `strip = "none"`), neither of which inherits from `[profile.dev]`. There are no Criterion `benches/` harnesses that would compile under the dev profile.

### Fixed

- **`async/sleep` now orders tasks correctly in WASM, and `async/timeout` is deterministic everywhere.** The scheduler moved from real wall-clock `Instant`s to a single **virtual clock**: `async/sleep`/`async/timeout` are measured in logical milliseconds that only advance when every task is blocked, jumping to the nearest pending deadline. Previously WASM (the browser playground) treated `async/sleep` as an immediate no-op, so a task sleeping 50 ms and one sleeping 5 ms both resumed instantly — losing duration ordering. Now a shorter sleep always wakes before a longer one, deterministically, on every platform (instant in WASM, real-time-paced on native — CLI scripts that sleep for rate-limiting still wait). This also unified the previously WASM-specific timeout handling into one code path. Two related fixes shipped alongside: a `0 ms` (or very short) `async/timeout` now lets synchronously-ready work finish instead of tripping pre-emptively, and `async/sleep` durations are capped at 1 day (mirroring `async/timeout`) so an out-of-range sleep can't wedge the scheduler.
- **`sema build` no longer hard-fails on imports that can't be resolved at build time.** The static import tracer now warns and skips an import it can't canonicalize/read or that resolves outside the project/packages dirs (e.g. a module written to `/tmp` at runtime, or a path computed dynamically), instead of aborting the build. A package that is declared-but-not-installed still hard-errors. This makes standalone-binary builds of programs that generate or load modules at runtime work end-to-end.
- **`llm/with-fallback` + response caching no longer sends the wrong provider's model id down the chain.** With caching enabled and no model pinned, the cache layer eagerly filled the request model with the *default provider's* default model before the fallback loop ran, which then bypassed each fallback provider's own per-provider model substitution (so e.g. an Anthropic model id could be sent to OpenAI on fallback). The cache key is now computed without mutating the request that flows into the loop, so per-provider model resolution is preserved whether or not caching is on.

## 1.17.1

MCP server stability fix.

### Fixed

- **MCP server no longer crashes on `compile`, `disasm`, or any `notebook/*` tool.** These handlers build a short-lived `Interpreter` (or notebook `Engine`) that owns LLM-provider Tokio runtimes. Dropping a plain runtime from inside the server's async stdio loop panics ("Cannot drop a runtime in a context where blocking is not allowed"), which under the release build's `panic = "abort"` aborted the whole server process — every subsequent tool call then failed with "connection closed". LLM-provider runtimes are now wrapped in a `BlockingRuntime` whose `Drop` calls `shutdown_background()`, so dropping an interpreter is safe in any context. Covered by an end-to-end regression test that drives the real `sema mcp` binary (`crates/sema/tests/mcp_e2e_test.rs`).

## 1.17.0

Tooling + VM release. Adds a built-in **MCP server** (`sema mcp`) so LLM clients can drive Sema in the host environment, makes the **DAP debugger** usable by default with verified breakpoints, evaluate/setVariable, and richer variable inspection, and runs **`(load …)` on the bytecode VM** so async/channels work in loaded files. The bytecode format moves to **v4** (now stack-verified on load, closing a memory-safety hole for untrusted `.semac`). Hardening across the new MCP/DAP surfaces and the formatter API followed an adversarial review and two rounds of mutation testing.

### Fixed

- **async/await and channels now work when running a compiled `.semac` file and under the DAP debugger.** Those execution paths previously ran the VM without initializing the async scheduler, so any async use failed with "no async scheduler registered"; the scheduler is now initialized consistently with running source.

### Added

- **`(load ...)` runs on the bytecode VM** — when the VM is the active backend, a loaded file's body is now compiled and run on the VM instead of the tree-walker. This makes VM-only features (async/await, channels) work inside loaded files and runs loaded code at VM speed. `(import ...)` remains tree-walked (its module isolation needs lexical env capture the VM does not yet provide; tracked in `docs/plans/2026-06-16-vm-module-loading.md`). Under the DAP debugger, loaded files still run outside the attached debug session, so breakpoints inside them are not hit (a one-time warning notes this).
- **Built-in MCP (Model Context Protocol) server** — `sema mcp` runs a stdio JSON-RPC 2.0 server that lets LLM clients (Claude Desktop, Cursor, Claude Code, …) inspect, compile, format, evaluate, disassemble, and build Sema code in the host environment. Ships core developer tools (`run_file`, `compile`, `eval`, `docs`, `fmt`, `disasm`, `build`, `info`), stateful notebook tools (`notebook/new`, `read`, `add_cell`, `update_cell`, `delete_cell`, `eval_cell`, `eval_all`, `export`) backed by a cached per-file evaluation engine, and user-defined tools via the `deftool` form (JSON-schema → positional args; visibility control via `:private`/`:mcp/expose` and `--include`/`--exclude`). Binaries produced by `sema build` accept `--mcp` to run as a standalone MCP server exposing their embedded tools. See PR #43 and the [MCP docs](https://sema-lang.com/docs/mcp.html).
- **DAP debugger ergonomics** — the debugger is now usable by default (works with `stopOnEntry: false`). Adds line-aware **verified breakpoints** that slide over blank/comment lines, `evaluate` and `setVariable` while paused (including write-through of a top-level `(set! …)` to in-scope locals/upvalues/globals), named upvalues under a *Closure* scope, named record-field expansion, lazy expansion of compound values, and pc-scoped locals so out-of-scope bindings are hidden. See PR #44 and the [DAP docs](https://sema-lang.com/docs/dap.html).

### Changed

- **Bytecode format bumped to version 4** — version 3 added per-function upvalue names; version 4 adds per-function local block-scope ranges, both used by the DAP variable inspector (so precompiled `.semac` shows correctly pc-scoped locals). Older `.semac` files are rejected with a clear "recompile from source" error; recompile with `sema compile`. See `website/docs/internals/bytecode-format.md`.
- **`.semac` bytecode is now stack-verified on load** — a sound abstract stack-depth verifier runs inside the deserializer and rejects unbalanced/underflowing bytecode (including crafted exception-handler depths) before execution, closing a memory-safety hole for untrusted/corrupt `.semac` files (audit finding C11 / ADR #56).
- **`sema-fmt` public API consolidated into a single entry point** (breaking for Rust consumers of the `sema-fmt` crate; `sema fmt` CLI flags, `sema.toml` config, LSP formatting, and the playground's `formatCode` JS API are all unchanged). `format_source(input, width)` and `format_source_opts(input, width, indent, align)` are replaced by `format_source(input: &str, opts: &FormatOptions)`. `FormatOptions { width, indent, align }` implements `Default` (width 80, indent 2, align off) and is now the single source of truth for formatter defaults — the CLI's `sema.toml` fallbacks and the LSP's formatting handler both derive from it instead of repeating the values.
- **`sema-fmt` internals cleaned up**: the test suite moved from an in-file `#[cfg(test)]` module to `crates/sema-fmt/tests/formatter_test.rs` (public-API integration tests), `formatter.rs` gained module- and method-level documentation describing the formatting pipeline and per-form layouts, and duplicated flat-rendering helpers were consolidated.

## 1.16.0

REPL + security-hardening release. The REPL foundation moved from rustyline to reedline (no user-facing flag changes, no script breakage), gaining syntax highlighting, bracket matching, ghost-text completion hints, an arrow-key value inspector, and the `,disasm` / `,apropos` commands. Alongside that, a whole-codebase security/correctness audit (`docs/bugs/2026-05-29-*`) was triaged and its P0 and P1 findings fixed — closing two denial-of-service / secret-leak P0s and a cluster of SSRF, path-traversal, UB, and editor-correctness P1s.

### Added

- **REPL syntax highlighting** with bracket matching as you type.
- **Ghost-text inline hints** suggesting completions from history and the global environment.
- **`,inspect <expr>`** opens an interactive arrow-key navigator for lists, vectors, and maps — drill into nested structures without re-typing accessors.
- **`,disasm <fn>`** prints the bytecode for a named function or top-level form.
- **`,apropos <pattern>`** searches global names by substring or regex.

### Changed

- **REPL foundation: rustyline → reedline.** No breaking changes to REPL commands or flags; the migration unlocks the highlighting/hinter/validator surface above. See PR #37.
- **VM "unbound global" errors carry a `Did you mean …?` hint** when the name is close to an existing binding (matches the tree-walker's behaviour).

### Fixed (security)

- **Gemini API key no longer sent in the URL query string** (P0). The key now travels in the `x-goog-api-key` header and the request-controlled `model` is validated before being interpolated into the path, closing both a key-leak-into-logs vector and an SSRF/path-injection vector.
- **Untrusted `.semac` can no longer crash the VM via `CallNative`** (P0). The native-table bounds check is now a real runtime check (was `debug_assert!`, compiled out in release).
- **Provider `base-url` SSRF blocked under the sandbox** (P1). When running untrusted/sandboxed code, `llm/configure` / `llm/configure-embeddings` reject base URLs pointing at loopback/private/link-local hosts (e.g. `169.254.169.254`); trusted CLI/REPL/notebook sessions keep full access so local proxies and Ollama still work. The check also decodes obfuscated `inet_aton` IP forms — decimal (`2130706433`), octal (`0177.0.0.1`), hex (`0x7f.0.0.1`), and short (`127.1`) — that resolve to internal addresses, so they can't slip past the gate.
- **Registry package-name path traversal blocked** (P1). `sema pkg add` now validates registry names before joining them into `~/.sema/packages/`, so a name like `../../etc/cron.d` can no longer escape the packages dir.

### Fixed (correctness & reliability)

- **`display` / `print` output is no longer erased in the interactive REPL.** Output without a trailing newline was wiped by the prompt repaint under the old rustyline REPL; the reedline migration fixes it, now guarded by a pty-driven regression test.
- **`DUP` on an empty operand stack returns a clean error instead of reading out of bounds** (P1, UB) — reachable only from crafted/corrupt bytecode.
- **Unbounded HTTP request bodies are capped at 16 MiB** (P1). `http/serve` returns `413` instead of buffering an arbitrarily large body into memory.
- **`ws/close` actually closes the socket** (P1). It now releases the sole outgoing sender (previously dropped a throwaway clone, so the connection stayed open until the handler returned).
- **Rate-limit retry no longer panics on a backward clock adjustment** (P1) — the elapsed-time subtraction now saturates.
- **The debugger no longer hangs on `stackTrace` while the program is running** (P1, DAP). State queries received mid-run are now answered instead of dropped, which previously leaked a blocking thread and froze the session.
- **LSP positions are now correct on lines containing emoji / astral characters** (P1). Sema spans count characters while LSP counts UTF-16 code units; the two are now converted in both directions, so diagnostics, go-to-definition, references, document highlights, and **rename** land on the right columns (rename could previously edit the wrong span on such lines).

### Security

- **Dependency bumps to clear 19 Dependabot advisories** (PR #38): `rand` 0.9.2 → 0.9.3 and 0.10.0 → 0.10.1, `rustls-webpki` 0.103.10 → 0.103.13 in the root workspace; `openssl` 0.10.75 → 0.10.80, `rand` 0.8.5 → 0.8.6, `rustls-webpki` 0.103.9 → 0.103.13 in `pkg/`; `pytest` 9.0.2 → 9.0.3 and `Pygments` 2.19.2 → 2.20.0 in the LSP e2e harness; `postcss` and `rollup` in the website.
- **VitePress 1.6.4 → 2.0.0-alpha.17** (PR #39) closes the vite `.map` path-traversal advisory (GHSA-4w7w-66w2-5vf9), which had no fix in the vite 5.x line vitepress 1 was pinned to.

### Docs

- The VM is now documented as the default backend across the website.
- Refreshed 1brc benchmark numbers.
- Added LSP audit harness design doc.
- Pruned shipped items from `docs/wip.md`.

## 1.15.0

Big quality-sweep release. ~120 audit findings triaged across six waves, of which ~60 shipped here. No new headline features — this release is about hardening, consistency, and error UX in the v1.14 async / sandbox / REPL surface.

### Fixed (correctness)

- **Top-level `(async ...)` side effects no longer vanish.** The CLI now drains pending tasks at exit. Previously a top-level spawned task whose promise wasn't awaited would be silently dropped along with its side effects.
- **`channel/close` reports the lost value** when called on a channel with a blocked sender. Previously: a generic "channel closed" error after the pending send was already lost.
- **`async/timeout` clamps absurd durations.** `(async/timeout 9999999999999 …)` now errors with a clear "exceeds maximum" message instead of waiting ~317 years.
- **Doubled error prefix on nested awaits removed.** `(await (async (await (async/rejected "boom"))))` now reports `async/await: task rejected: boom` instead of `Eval error: async/await: task rejected: Eval error: async/await: task rejected: boom`.
- **`http/file` is now sandbox-gated** (`FS_READ` + path-check). Previously it canonicalized arbitrary host paths and served them to network clients even under `--sandbox=strict --allowed-paths=./data`.
- **`db/exec` / `db/exec-batch` / `db/query` / `db/query-one` / `db/last-insert-id` / `db/tables` are now sandbox-gated** (`FS_WRITE` / `FS_READ`). SQL `ATTACH DATABASE` could previously bypass `--allowed-paths`.
- **`sys/home-dir` / `sys/user` / `sys/temp-dir` / `sys/cwd` now require `ENV_READ`.** They were leaking environment values while sibling `env` / `sys/env-all` were already gated — inconsistent surface.
- **`shell` now requires both `SHELL` and `PROCESS`.** Subprocess execution is properly classified as a process operation.
- **`string/repeat` validates count `>= 0`** before the `usize` cast (was a user-input panic on negative).
- **`abs i64::MIN` errors** via `checked_abs` (was returning `i64::MIN`).
- **`nth` / `take` / `drop` reject negative indices** with a clear error + hint (were silently casting i64 → huge usize, producing confusing errors or returning wrong results).
- **Notebook engine now honors a wall-clock per-cell deadline** (env `SEMA_NOTEBOOK_TIMEOUT_MS`, default 30 s). `(while #t)` and infinite recursion no longer brick the server.
- **Notebook `undo_last_cell` restores downstream stale flags** it marked. Previously the documented "downstream stale markers are reverted on undo" behavior was false; downstream cells stayed stale forever after undo.
- **VM closures called from stdlib HOFs can now yield** (fix shipped in 1.14.3, listed here for completeness with the rest of the audit work). See 1.14.3 entry for details.

### Changed (async semantics pass — A1 + A4 + D2)

- **`(async/cancel p)` returns a boolean** — `#t` if the call actually transitioned the promise into `Cancelled`, `#f` if there was nothing to cancel (already resolved / rejected / cancelled, or never spawned via `async/resolved` / `async/rejected`). Previously: returned `nil` on success and **errored** with `"async/cancel: cannot cancel a non-spawned promise"` for never-spawned promises. Cancellation is now strictly best-effort and never raises.
- **Cancellation is now a peer `PromiseState::Cancelled` variant** instead of `Rejected("cancelled")`. `(async/cancelled? p)` matches the variant directly — a user `(async/rejected "cancelled")` no longer fools the predicate. `(async/rejected? p)` returns `#f` for cancelled promises (the four state predicates now cleanly partition the terminal states).
- **Awaiting a cancelled promise** raises `"async/await: task was cancelled"` (with a hint) instead of surfacing as `"task rejected: cancelled"`. `async/all` and `async/timeout` also distinguish cancellation from rejection in their error messages.
- **Scheduler ready-task pickup is now strictly FIFO.** Previously `swap_remove` rearranged the queue and produced a LIFO-feeling surface under contention: three sequential channel sends followed by three sequential receives returned `(1 3 2)` instead of `(1 2 3)`. The fix uses `Vec::remove` (O(n) per pickup, negligible for typical task counts).
- **`(force x)` on a non-thunk now errors** instead of silently passing the value through.

### Changed (canonical naming, Decision #59)

Legacy names stay registered as aliases; new code should prefer the canonical form.

| Legacy | Canonical |
|---|---|
| `any` | `any?` |
| `every` | `every?` |
| `time-ms` | `time/now-ms` |
| `hash-map` | `map/new` |
| `promise-forced?` | `async/forced?` |
| `tools->routes` | `route/from-tools` |
| `make-bytevector` | `bytevector/make` |
| `bytevector-{length,u8-ref,u8-set!,copy,append,->list}` | `bytevector/{length,u8-ref,u8-set!,copy,append,to-list}` |
| `list->bytevector` | `bytevector/from-list` |

**Path operations consolidated.** `path/dirname` / `path/dir`, `path/basename` / `path/filename`, `path/ext` / `path/extension` are no longer independent registrations with divergent edge-case behavior — they share a single implementation. Behavior is now uniform: no-parent / no-extension returns `""` (was `nil` for the legacy names). Canonical names are `path/dir`, `path/filename`, `path/extension`.

### Changed (error UX)

- 52 stdlib functions now attach a `.with_hint(…)` to their type errors pointing at the expected argument shape (`get`, `assoc`, `dissoc`, `map`, `filter`, `foldl`, `for-each`, `sort-by`, `partition`, `nth`, `take`, `drop`, `json/decode`, arithmetic, etc.).
- `cond` clause errors now use the `cond:` prefix matching the rest of the special-form family (`case:`, `match:`, `do:`, `let:`).
- `/`, `mod` divide-by-zero errors carry function prefix + hint (`"/: guard with (if (zero? d) ... (/ n d))"`).
- `json/decode`, `toml/decode`, `csv/parse`, `time/parse` parse errors now include line/column where available + actionable hints.
- `string-ref` out-of-bounds errors include the string length and a 0-based-indexing hint.

### Changed (CLI / REPL)

- **`sema notebook run` prints captured stdout** (was swallowing it for headless runs).
- **`sema` file-not-found wording unified** across `--load`, `<file>`, `compile`, `build`, `fmt`, `ast`. Now: `error: file not found: <path>` (was three different shapes, some leaking `(os error 2)`).
- **`sema notebook` (no subcommand) prints a proper error line** before help. Previously: exited 2 with help text and no `error:` line.
- **`sema build` pre-flights `--output` writability.** Previously it ran four of five steps before failing on permission denied.
- **`sema -e EXPR <FILE>` is now an explicit clap conflict.** Previously the positional file was silently dropped.
- **`--vm` is a hidden no-op alias** so muscle memory from older docs doesn't get "unexpected argument" (VM is the default since v1.14).
- **REPL silent-define fixed.** `(define x …)` now prints `; defined x` (dim) instead of nothing.
- **REPL EOF on unterminated input** now reports `error: unterminated input at EOF` and exits 1 (was: silently dropped the buffered form).
- **REPL `,env`** snapshots prelude keys at start and filters them out — shows only user-added bindings.
- **REPL `,doc` reports VM closures correctly** (`square : lambda (arg0)` instead of `native-fn`) and falls back to builtin docstrings for natives and special forms.
- **REPL accepts bare `quit` / `exit` / `:q`** alongside `,quit` / `,exit` / `,q`.

### Changed (LSP)

- **`workspace/symbols` now iterates the workspace scanner's `import_cache`** in addition to open documents. Previously the workspace scanner ran but its results were invisible to Ctrl+T.
- **Code lens / executeCommand handlers use the parse cache.** Previously they re-parsed the document on every keystroke-driven request.
- **Folding ranges require `>= 2` visible lines** — cuts the per-paren noise that was clogging the gutter for any nested list.
- LSP shutdown 2-second force-exit now carries a `TODO(tower-lsp#399)` comment with the upstream link.

### Changed (docs & website)

- Stdlib doc pages corrected for ~12 documented inaccuracies: `(/ 10 3)` returns float not int; `list/index-of` returns `nil` not `-1`; `print` is not an alias for `display`; the `foldl` consumer example in concurrency.md actually works; `path/extension` of `"Makefile"` returns `""`; `(type X)` returns keyword not string; `while` is now documented; `1e10` was removed (reader doesn't accept scientific notation); etc.
- Sandbox capability table in `cli.md` regenerated from actual `register_fn_gated` / `register_fn_path_gated` call sites (was missing ~15 gated functions across `fs-read`, `fs-write`, `network`, `process`, and the `serial` capability for `--sandbox=strict`).
- `sema fmt --json` flag documented; the bogus `sema notebook export -f` short flag removed.
- New "Scheduling guarantees" section in `concurrency.md` documenting FIFO pickup + wake order + cooperation.
- New `website/docs/stdlib/serial.md` covering the `serial/*` functions (added in v1.13 but undocumented).
- Notebook docs got a "REST API" section + VFS scope warning.

### Added

- `PromiseState::Cancelled` variant in `sema-core`.
- `EvalContext::eval_deadline` (Cell<Option<Instant>>) honored by both the trampoline and the VM dispatch loop. The notebook engine uses it via `SEMA_NOTEBOOK_TIMEOUT_MS`.
- New dual-eval / vm-async tests across the audit (~30 net new tests pinning post-fix behavior, including 8 for the async semantics pass alone, 5 for the input-validation cluster, regression tests for T2 undo, etc.).
- New playground examples in a `Concurrency` category (`channels.sema`, `parallel-tasks.sema`, `timeout.sema`).
- 12 `// SAFETY:` blocks added to previously-unjustified `unsafe { … }` blocks in the VM and `Value::view` heap-tag dispatch.

### Internal

- `get_sequence` in stdlib HOFs returns `&[Value]` instead of allocating a fresh `Vec<Value>` per call. No measurable perf change on the HOF benchmark — kept as a code-quality improvement.
- `dual_eval_error_tests!` macro extended with a `name : input => "expected_substr"` form. 58 of 59 existing call sites migrated to assert specific error substrings instead of just `.is_err()`.
- `MAKE_LIST` / `MAKE_VECTOR` opcodes use `Vec::split_off` instead of `drain(start..).collect()`.

### Known Limitations

- **VM `set!` through stdlib HOF callbacks is silently lost** (audit finding C1). `(let ((c 0)) (map (fn (x) (set! c (+ c x))) (list 1 2 3)) c)` returns `0` on the VM and `6` on the tree-walker. Root cause is the eager-close + dual-write upvalue model; the planned fix is an open-upvalue runtime (see `docs/adr.md` #55 and `docs/limitations.md` #31). Workaround: use `--tw`, or thread state via `foldl` instead of captured `set!`. Related symptoms: `(type (fn (x) x))` is `:native-fn` on VM vs `:lambda` on TW; VM caught-error maps are missing `:stack-trace`.
- **`.semac` bytecode loading is unsafe from untrusted sources** (audit finding C11). `validate_bytecode` does not abstract-interpret the instruction stream for stack balance; the VM's `pop_unchecked` (90+ call sites) assumes stack-balanced bytecode, so a hand-crafted `.semac` with a leading `Pop` triggers UB in release builds. Treat `.semac` files as trusted-source-only until the stack-depth verifier in `docs/adr.md` #56 lands.

## 1.14.3

### Fixed

- **Stdlib higher-order functions can now yield** — `for-each`, `map`, `filter`, `foldl`, `foldr`, `reduce`, `sort-by`, `partition`, `any`, `every`, `apply`, etc. now correctly suspend when their lambda callback performs an async operation (`channel/send` on a full buffer, `channel/recv` on an empty one, `await`, `async/sleep`). Previously, the inner closure's `AsyncYield` was translated to `"async yield outside of scheduler context"` and surfaced as a deadlock in the owning task, because VM closures called from outside the VM hit a fallback path that ran them on a fresh VM with `vm.run` (which can't yield). The fallback now routes through the scheduler when in async context, registering the closure as a real task and re-entering the (already re-entrant) scheduler until it completes.
- **Yielding native passed directly to a HOF now errors clearly** — patterns like `(map channel/recv (list ch ch ch))` previously silently coalesced yields across iterations and produced wrong results (sometimes returning a single value instead of a list). They now raise an explicit error pointing to the lambda-wrap workaround: `(map (fn (c) (channel/recv c)) ...)`.

### Added

- `website/docs/stdlib/concurrency.md` — new "Async ops inside higher-order functions" section explaining the lambda-wrap idiom.

## 1.14.2

### Fixed

- **npm publish workflow** — switched the GitHub Actions runner to Node 24.x so npm has a working `arborist`. Node 22.22.2's bundled npm was missing `promise-retry`, causing every `npm install` / `npm publish` to fail since v1.13.0. Identical source to v1.14.1; this release exists to ship the four missing npm versions (`1.12.3`, `1.13.0`, `1.14.0`, `1.14.1`, `1.14.2`) by getting the workflow green again.

## 1.14.1

### Fixed

- **Linux release builds** — added `libudev-dev` to the cargo-dist apt dependency list so the `serialport` crate (transitive `libudev-sys`) compiles on the GitHub Actions Linux runners. Without this, the `Release` workflow's `build-local-artifacts (x86_64-unknown-linux-gnu)` and `(aarch64-unknown-linux-gnu)` jobs failed during 1.14.0, blocking the GitHub release page, Homebrew tap update, and binary uploads. 1.14.0 was published successfully to crates.io but had no downloadable binaries; 1.14.1 is the same code with a working binary release.

## 1.14.0

### Added

- **VM async concurrency** — cooperative VM-per-task scheduler with promises and channels. Each `(async/spawn fn)` creates a dedicated VM sharing globals/functions with the parent; round-robin scheduling, no replay, side effects execute exactly once. Async features are **VM-only** (tree-walker returns a clear error).
  - **Special forms**: `(async body...)`, `(await promise)`
  - **Promise stdlib**: `async/spawn`, `async/await`, `async/all`, `async/race`, `async/sleep` (real timing), `async/timeout`, `async/resolved`, `async/rejected`, plus predicates
  - **Channel stdlib**: `channel/new`, `channel/send`, `channel/recv`, `channel/try-recv`, `channel/close`, `channel/closed?`, `channel/count`, `channel/empty?`, `channel/full?`
  - **Cancellation**: `async/timeout` enforces real deadlines; tasks cancel cleanly
  - **Yield mechanism**: thread-local signal checked after every native call; on yield the VM leaves a placeholder on the stack and resumes when the scheduler wakes the task
  - **Re-entrant scheduler**: nested `async/spawn` and `async/await` inside tasks work correctly
  - **New value types**: `AsyncPromise` (tag 28), `Channel` (tag 29) with full NaN-box support
  - **Docs**: new `/docs/stdlib/concurrency.html` reference page; `async`/`await` in special-forms docs
- **Interactive CLI primitives** — terminal UI building blocks (Unix-only, no-op stubs elsewhere):
  - **EOF detection**: `io/read-line` now returns `nil` on EOF (was `""`); new `io/eof?` predicate; `io/flush` for explicit stdout flush
  - **Raw-mode TTY**: `io/tty-raw!` / `io/tty-restore! token` via `cfmakeraw`/`tcsetattr`
  - **Keystroke reader**: `io/read-key` and `io/read-key-timeout ms` returning a map (`:char` / `:ctrl` / `:key` / `:alt`); handles CSI/SS3 escape sequences (arrow keys, F-keys, Page Up/Down, Delete), UTF-8 multi-byte chars with continuation timeout, and control characters
  - **Terminal size**: `sys/term-size` → `{:rows N :cols M}` via `ioctl(TIOCGWINSZ)`
  - **Signal hooks**: `sys/on-signal :winch|:int|:term callback` + `sys/check-signals` (async-signal-safe handlers, callbacks invoked from event loop)

### Changed

- **`io/read-line` returns `nil` on EOF** instead of `""` — programs can now distinguish closed stdin from empty input. Use `io/eof?` for non-breaking checks.

## 1.13.0

### Added
- **Notebook interface** (`sema notebook`) — Jupyter-inspired cell-based notebook with browser UI, stdout capture, single-cell undo with environment rollback, Alpine.js templates, `.sema-nb` JSON format, Sema branding (black/gold palette)
- **SQLite integration** — `db/open`, `db/open-memory`, `db/exec`, `db/exec-batch`, `db/query`, `db/query-one`, `db/last-insert-id`, `db/tables`, `db/close` via bundled rusqlite; parameterized queries, WAL mode, foreign keys enabled by default
- **Typed numeric arrays** — `f64-array` and `i64-array` types with dedicated VM intrinsics (15,000x faster than list foldl for numeric workloads)
- **VM intrinsics** — `Mod` and `Nth` opcodes for faster modulo and indexed access
- **Loop macros** — `dotimes` and `for-range` counted iteration macros
- **Meta package registry** — GitHub-linked packages with upstream redirect, SeaORM migration, multi-database support (SQLite/PostgreSQL/MySQL)
- **Registry admin panel** — Dashboard with user/package management, audit logging, moderation queue, ban enforcement
- **Download tracking** — Daily download aggregation with sparkline visualization
- **Package README display** — Server-side GitHub-flavored markdown rendering with syntax highlighting
- **Package reporting** — "Report this package" feature with moderation queue
- **Demo notebook** (`examples/notebook/demo.sema-nb`) — 16-cell Sema language tour
- **Notebook E2E tests** — 41 Playwright browser tests
- **Registry E2E tests** — 63 Playwright browser tests + 69 Rust integration tests
- **`time/ms`** — Millisecond timestamp stdlib function

### Changed
- `make examples` now skips `eliza.sema` (interactive) and `eliza-web.sema` (server) to prevent blocking during smoke tests
- Package registry migrated from raw sqlx queries to SeaORM entity models (13 entities)

### Fixed
- Notebook stdout capture — `println`/`display`/`print` output now appears in cell output instead of server terminal

## 1.12.3

### Added

- **Custom validation predicates for `llm/extract`** — field specs now support `:validate` with a predicate function that runs after type checking. Failed predicates trigger the existing retry/re-ask loop with actionable error context. Example: `{:amount {:type :number :validate #(> % 0)}}`.
- **Optional fields in `llm/extract` schemas** — field specs with `:optional #t` no longer trigger "missing key" errors when absent from the LLM response. Example: `{:bio {:type :string :optional #t}}`.
- **Custom validation error messages** — field specs support `:message` for human-readable error text used in re-ask prompts. Example: `{:age {:type :number :validate #(>= % 0) :message "age must be non-negative"}}`.

## 1.12.2

### Fixed

- **LLM functions now accept both lists and vectors** — `llm/chat`, `llm/classify`, `llm/batch`, `llm/embed`, `llm/pmap`, `llm/similarity`, `llm/token-count`, `llm/with-fallback`, and tool parameter extraction all now accept vectors `[...]` in addition to lists `(list ...)`. Previously, passing a vector (e.g., `[(message :user "hi")]`) to `llm/chat` would fail with `"expected list of messages or prompt, got vector"`. Added `Value::as_seq()` helper that matches both list and vector types.
- **Docs and examples updated** — all LLM examples in the website, README, and example files now use canonical `(list ...)` syntax.

## 1.12.1

### Added

- **ELIZA chatbot example** — `examples/eliza.sema`, a faithful reimplementation of Weizenbaum's 1966 chatbot with keyword priorities, wildcard pattern matching, pronoun reflection, and response cycling.
- **ELIZA web interface** — `examples/eliza-web.sema`, a self-contained retro CRT-styled web UI for the ELIZA chatbot using `http/serve` with `POST /chat` endpoint.
- **HTTP server test suite** — ~110 new tests across dual-eval, unit, and integration tiers:
  - 70 dual-eval tests for response helpers (`http/ok`, `http/created`, `http/redirect`, `http/html`, `http/text`, etc.)
  - 27 router unit tests (matching, params, wildcards, trailing slashes, method dispatch, handler errors)
  - WebSocket integration tests (multi-message echo, server-initiated close)
  - SSE streaming tests (multiple events, content-type verification)
  - Error resilience tests (handler panic recovery, concurrent requests, large bodies, custom headers)
  - Middleware pattern tests (CORS wrapper, logging wrapper)
  - Construction error tests for `http/router`, `http/stream`, `http/websocket`
- **Correctness test suite** — ~140 new tests across the core language:
  - 78 datetime dual-eval tests (leap year, midnight rollover, epoch, century leap, error cases)
  - 27 shadowed-builtin tests (all foldable operators across `let`, `let*`, `letrec`, `lambda`, `define`, `do`)
  - Float edge-case tests (`-0.0` equality, `eq?`, `equal?`, `zero?`, collection membership)
  - Unicode string tests (`string/index-of`, `string/last-index-of` with multi-byte characters)
  - String error tests (negative/OOB indices for `string-ref` and `substring`)
- **LSP refactor** — split helpers and scope analysis out of monolithic `lib.rs` into `helpers.rs` and `scope.rs`; added special form documentation for hover.
- **Formatter** — added `--json` output mode with NDJSON multi-file support and `file` field.
- **VM** — optimized debug hook hot path; replaced `unsafe transmute` in `Op::from_u8()` with safe match + compile-time exhaustiveness check.
- **VM** — removed dead `NamedLet` variant, `resolve_named_let`, and `compile_named_let` (desugared to `letrec+lambda` in lowering since Decision #52; code was unreachable).
- **VM** — unified `CoreExpr` and `ResolvedExpr` into a single generic `Expr<V>` type, halving the surface area for new language constructs.
- **VM** — per-instruction inline cache for `LoadGlobal`/`CallGlobal`, replacing the 256-slot direct-mapped hash cache. Each instruction gets a dedicated cache slot, eliminating hash collisions. Bytecode format bumped to v2.
- **VM** — Lua-style open upvalues: upvalue cells hold a stack index instead of an eagerly-copied value, closed at frame exit (Return, TailCall, exception unwind) and before non-VM calls. Eliminates the `has_open_upvalues` branch and dual-write pattern from 10 LoadLocal/StoreLocal opcodes.
- **VM** — `compile_program_with_spans` now returns `CompiledProgram` struct (was a tuple).
- **file/read-lines** — switched from `split('\n')` to `.lines()`, correctly handling `\r\n` line endings. Empty files now return an empty list instead of a single-element list containing `""`.
- **kv/open** — malformed JSON in an existing backing file now raises an IO error instead of silently falling back to an empty store.

### Fixed

- **VM** — optimizer now correctly skips constant folding when builtins (`+`, `-`, `*`, `/`, `<`, `>`, `=`, `not`, etc.) are shadowed by local bindings. Previously `(let ((+ *)) (+ 3 4))` would be miscompiled to `7` instead of `12`. The fix tracks shadowed names through all binding forms (`let`, `let*`, `letrec`, `lambda`, `do`, `try/catch`) during optimization.
- **VM** — compiler no longer emits intrinsic opcodes (`Op::AddInt`, etc.) for builtins that are redefined via top-level `define`. Previously `(begin (define + *) (+ 3 4))` would ignore the redefinition and use the hardwired addition opcode.
- **VM** — `Op::Negate` and `fold_unary_op` now use `wrapping_neg()` instead of bare `-n`, matching the stdlib's behavior and avoiding panics in debug builds on `i64::MIN`.
- **VM** — `vm_div` and optimizer division now use exact integer arithmetic (`x % y == 0` → `x / y`) instead of casting through `f64`, avoiding precision loss for integers above 2^53.
- **string/index-of**, **string/last-index-of** — fixed byte-offset vs character-offset bug; now correctly returns character indices for multi-byte strings (e.g., `(string/index-of "café world" "world")` now returns `5`, not `7`).
- **string-ref** / **substring** — negative indices now raise clear error messages (e.g., "index -1 must be non-negative") instead of silently wrapping via `as usize` and giving misleading "out of bounds" errors.
- **Equality** — `Value::PartialEq` for floats now uses IEEE 754 equality (`a == b`) instead of bit comparison. `-0.0` and `0.0` compare as equal via `equal?` and `eq?`, and `Value::Hash` normalizes `-0.0` so equal values hash identically.
- **Float ordering** — `Value::Ord` now uses `f64::total_cmp()` instead of `to_bits().cmp()`, fixing incorrect ordering of negative floats (previously all negatives sorted after all positives).
- **split_identifier_words** — uses `chars().count()` instead of byte `len()` for word boundary detection, fixing potential incorrect splits with multi-byte uppercase characters.
- **http/stream**, **http/websocket** — now validate that the argument is a function at construction time. Previously `(http/stream 42)` silently accepted non-functions, only failing later when the server tried to call them.
- **Docs** — `string/index-of` docs corrected from "byte index" to "character index"; `string/last-index-of` docs corrected from "-1" to "nil" for not-found return value.
- **CI** — fixed lychee link checker config, broken doc link, and git test identity issues.
- **VM** — inner define forward references now work correctly (R5RS `letrec*` semantics). Functions like `(define (a) (b)) (define (b) 42)` inside a function body can forward-reference each other. This fixes the nqueens benchmark which was broken on the VM.
- **VM** — fixed stale upvalue cell reuse when local slots are reused across named-let scopes with intervening native calls. `close_open_upvalues` now clears entries after closing, preventing `make_closure` from reusing Closed cells containing old variable values.
- **I/O** — `display` and `print` now flush stdout immediately, fixing missing prompts before `read-line` in interactive programs.
- **Test suite hardening** — comprehensive audit and fix of fragile tests across the entire codebase:
  - Migrated 20 tests from hardcoded `/tmp` paths to unique temp directories
  - Added read timeouts and `wait_for_event()` helper to DAP integration tests
  - Combined racing VFS `OnceLock` tests into single sequential test
  - Replaced exact float equality with epsilon comparisons for transcendental functions
  - Added structural `matches!` assertions on error variants alongside display checks
  - Fixed deftool tests to verify tool metadata instead of unrelated lambda calls
  - Used `CARGO_MANIFEST_DIR` for CWD-independent glob tests
  - Widened timezone-sensitive timestamp ranges
  - Added `#[cfg(unix)]` guards on Unix-specific tests (shell, which, path separators)
  - Replaced eval-tw oracle with hand-constructed `Value::list()` in foundational dual-eval tests
  - Wrapped order-dependent collection tests in `sort` for BTreeMap independence
  - Documented 10 test fragility categories in `docs/bugs/`
- **Test error assertions** — replaced ~40 fragile `.contains("expects")`/`.contains("Type error")` string assertions with structural `SemaError::Arity`/`SemaError::Type` variant matching via new `assert_arity_error()`/`assert_type_error()` helpers.

## 1.12.0

### Added

- **Language Server Protocol (LSP)** — new `sema-lsp` crate (`crates/sema-lsp/`) with `sema lsp` subcommand providing a full-featured LSP server for Sema:
  - **Parse diagnostics** — real-time error squiggles for syntax errors with error recovery (reports multiple errors). Uses `read_many_with_spans_recover` for resilient parsing.
  - **Compile-time diagnostics** — unbound variable, arity mismatch, and invalid form detection via `sema_vm::compile_program`, shown as warnings.
  - **Completion** — special forms, stdlib builtins, user-defined symbols, and scope-aware local bindings (let/lambda params). Local bindings sort before globals.
  - **Go to definition** — user-defined symbols (same file), local bindings (lambda params, let variables), cross-file module definitions via import/load path resolution, and import path strings → file navigation.
  - **Hover documentation** — 160+ builtin docs scraped from sema-lang.com, user function signatures with params, special form labels, and imported symbol provenance.
  - **Find all references** — scope-aware: local variables only show same-scope references; top-level symbols search across all open documents, excluding shadowed occurrences.
  - **Rename** — scope-aware: renaming a local binding only renames within its scope; renaming a top-level symbol renames across all open files, skipping shadowed locals. Blocks renaming builtins and special forms.
  - **Document symbols** — outline view of all top-level definitions (defun, defn, define, defmacro, defagent, deftool) with symbol kinds and precise name ranges.
  - **Workspace symbols** — search user definitions across all open documents.
  - **Signature help** — parameter highlighting for user-defined and imported functions, with builtin doc fallback.
  - **CodeLens** — "▶ Run" lens on every top-level form, executing via `sema eval` subprocess with inline result display via `sema/evalResult` custom notification.
  - **Scope tree** (`scope.rs`) — lexical scope analysis built from the AST, tracking all binding forms: `define`, `defun`/`defn`, `defmacro`, `lambda`/`fn`, `let`/`let*`/`letrec`, named `let`, `match`, `do`, `try`/`catch`, `for` variants. Powers scope-aware rename, references, go-to-definition, and completion.
  - **Threading model** — dedicated backend thread owns all `Rc` state; async LSP handlers communicate via channel + oneshot.
  - **Caching** — per-document `CachedParse` (AST, SpanMap, symbol spans, scope tree) updated on every edit; per-import-file cache with mtime invalidation. All request handlers use cached data (no redundant re-parsing).

- **Debug Adapter Protocol (DAP)** — new `sema-dap` crate (`crates/sema-dap/`) with `sema dap` subcommand for step-debugging Sema programs:
  - **VM debug hooks** — `DebugState` with breakpoint management, step modes (StepIn, StepOver, StepOut, Continue), and per-instruction debug callback in the VM run loop.
  - **Source span propagation** — compilation pipeline now tracks source file and spans through lowering → optimization → resolution → compilation, enabling source-level debugging.
  - **Debug inspection** — stack, locals, and upvalue inspection methods on the VM for variable display during paused execution.
  - **DAP server** — stdio-based JSON transport implementing initialize, launch, setBreakpoints, continue, next, stepIn, stepOut, threads, stackTrace, scopes, variables, evaluate, and disconnect.
  - **VS Code integration** — launch configuration example for VS Code DAP client.

- **IntelliJ IDEA plugin** (`editors/intellij/`) — full IDE support via LSP4IJ:
  - Syntax highlighting (keywords, strings, numbers, comments, symbols, keywords).
  - Custom lexer matching Sema's syntax (`:keywords`, `#"regex"`, `f"strings"`, `#| block comments |#`).
  - Brace matching and commenting (line `;` and block `#| |#`).
  - Run configurations for `.sema` files.
  - File type registration for `.sema` and `.semac` with custom icons.
  - LSP client with `sema/evalResult` notification handling and inline result display.
  - Color settings page with configurable syntax colors.

### Changed

- **`Span` derives `PartialEq, Eq`** — enables scope tree reference comparison without manual field matching.

### Documentation

- **DAP design doc** — `docs/plans/2026-02-25-dap-debug-adapter.md` and implementation plan.
- **IntelliJ plugin plan** — `docs/plans/2026-02-25-intellij-plugin.md` and eval result notification spec.
- **LSP docs updated** — `website/docs/lsp.md` updated with rename, references, document symbols, signature help.
- **CLI docs updated** — `website/docs/cli.md` updated with `sema lsp` and `sema dap` subcommands.
- **Editors docs updated** — `website/docs/editors.md` updated with IntelliJ plugin section.

### Internal

- **`sema-vm` debug module** — new `debug.rs` with `DebugState`, `StepMode`, breakpoint tracking, and `source_file` on `Function`.
- **`sema-vm` span tracking** — `CoreExpr` nodes carry source spans through the compilation pipeline; `Chunk.spans` populated during normal compilation.
- **LSP builtin docs** — `builtin_docs.rs` generates markdown documentation for 160+ stdlib functions from curated data.
- **111 LSP tests** — comprehensive test suite covering diagnostics, completion, symbol extraction, scope tree resolution, rename scoping, and reference scoping.

## 1.11.0

### Added

- **Auto-gensym (`foo#`)** — Clojure-style automatic gensym in quasiquote templates. Symbols ending with `#` inside backtick forms are replaced with unique generated symbols, preventing variable capture in macros. Same `foo#` within one quasiquote maps to the same gensym; each quasiquote evaluation gets fresh symbols. Works in both tree-walker and bytecode VM. Built-in `some->` macro updated to use `v#` instead of hardcoded `__v`. Manual `(gensym)` and auto-gensym share a single counter to prevent collisions.
- **Code formatter (`sema fmt`)** — built-in formatter with Lisp-aware indentation for body forms, binding forms, clause forms, threading macros, and conditionals. Supports `--check`, `--diff`, `--width`, `--indent`, and `--align` flags. Preserves all comments, shebang lines, and multi-line strings. Idempotent output.
- **Project configuration (`sema.toml`)** — project-level config file with `[fmt]` section for `width`, `indent`, and `align` settings. Discovery walks up from CWD. CLI flags override config values.
- **Decorative alignment** — opt-in column alignment (`--align`) for consecutive defines, cond/case/match clauses, and let bindings.
- **Playground formatter** — "Fmt" button in the playground toolbar, powered by the formatter compiled to WASM.

- **Package manager (`sema pkg`)** — full CLI subcommand for managing Git-based packages: `sema pkg add` (install + auto-add to `sema.toml`), `sema pkg remove` (uninstall + auto-remove from `sema.toml`), `sema pkg install` (restore all deps from manifest), `sema pkg update`, `sema pkg list`, `sema pkg init`. Packages resolve from `~/.sema/packages/` with `package.sema` entrypoint convention.
- **Lock file (`sema.lock`)** — reproducible builds via `sema.lock`. Records exact commit SHAs for git packages and SHA256 checksums for registry packages. `sema pkg install` reads existing lock entries and resolves missing ones. `sema pkg install --locked` fails if lock is missing or out of sync with `sema.toml` (for CI). `sema pkg add`, `update`, and `remove` automatically maintain lock entries. Strict lock parsing with actionable error messages. Version/ref mismatch detection between `sema.toml` and `sema.lock`.
- **Package imports** — `(import "pkg-name")` now resolves packages from the local package store. Supported in both tree-walker and `sema build` import tracer. VFS-first resolution for bundled executables.
- **`toml/decode` and `toml/encode`** — new stdlib module for TOML parsing and serialization.
- **Prompt/conversation APIs** — 12 new LLM builtins: `prompt/append` (variadic), `prompt/concat`, `prompt/fill`, `prompt/slots`, `conversation/system`, `conversation/set-system`, `conversation/filter`, `conversation/map`, `conversation/say-as`, `conversation/token-count`, `conversation/cost`.
- **Static file serving** — `http/file` function and `:static` route type in `http/router` for serving static files with automatic MIME type detection, path traversal protection, directory `index.html` resolution, and SPA fallback.
- **Destructuring bind** — `let`, `define`, and lambda parameters now support destructuring lists (`(let (((a b) (list 1 2))) a)`), vectors, maps (`:keys` shorthand), and nested patterns. Works in both tree-walker and VM.
- **Pattern matching (`match`)** — `(match expr (pattern body) ...)` with literal, list, vector, map, `when` guards (`(pattern when guard body)`), rest (`&`), and wildcard (`_`) patterns. Dual-eval tested.
- **Multimethods (`defmulti`/`defmethod`)** — dispatch on return value of a discriminator function. Supports `:default` fallback method.
- **Regex literals** — `#"pattern"` raw string syntax for regex patterns. No escape processing except `\"`. Compiled to regex values at runtime via `regex/match`, `regex/find-all`, etc.
- **F-strings** — `f"Hello ${name}, you are ${(+ age 1)} years old"` with embedded `${expr}` interpolation.
- **Threading macros** — `->` (thread-first), `->>` (thread-last), `as->` (thread-as), `some->` (nil-short-circuiting) for pipeline-style data transformation.
- **Short lambdas** — `#(+ %1 %2)` Clojure-style anonymous function shorthand with `%` (alias for `%1`) and `%1`–`%9` positional parameters.
- **Nested map operations** — `get-in`, `assoc-in`, `update-in` for deep map access and modification.
- **Web server** — `http/serve` with Axum-based routing, path/query params, SSE streaming, and WebSocket support. Response helpers: `http/ok`, `http/created`, `http/no-content`, `http/not-found`, `http/html`, `http/text`, `http/redirect`, `http/error`, `http/stream`, `http/websocket`. Routing via `http/router`.
- **`sema build`** — compile Sema programs into standalone executables. Traces imports recursively, bundles source into a VFS archive appended to the binary. Auto-detected on load.
- **Cross-compilation (`sema build --target`)** — build standalone executables for other platforms. Downloads and caches pre-built runtime binaries from GitHub Releases. Supports `--target linux`, `--target macos`, `--target windows`, full triples, and `--target all`. Use `--no-cache` to force re-download, `--runtime` for custom binaries, or `SEMA_RUNTIME_BASE_URL` for self-hosted runtimes. Actionable error hints for download failures, format mismatches, and common mistakes.
- **`string/intern`** — opt-in string value interning with thread-local intern table. Returns shared `Rc<String>` for O(1) equality via NaN-boxed pointer comparison.
- **`while` special form** — `(while condition body...)` loop with imperative mutation. Returns the last body value or `nil`. Works in both tree-walker and VM.
- **Module/function aliases for legacy Scheme names** — 43 new slash-namespaced aliases: `string/length`, `string/append`, `string/ref`, `string/slice` (for `substring`), `string/to-symbol`, `symbol/to-string`, `string/to-keyword`, `keyword/to-string`, `number/to-string`, `string/to-number`, `string/to-float`, `char/to-integer`, `integer/to-char`, `char/to-string`, `string/to-char`, `string/to-list`, `char/alphabetic?`, `char/numeric?`, `char/whitespace?`, `char/upper-case?`, `char/lower-case?`, `char/upcase`, `char/downcase`, `map/new`, `map/deep-merge`, `map/get-in`, `map/assoc-in`, `map/update-in`, `bytevector/new`, `bytevector/length`, `bytevector/ref`, `bytevector/set!`, `bytevector/copy`, `bytevector/append`, `bytevector/to-list`, `list/to-bytevector`, `string/to-utf8`, `utf8/to-string`, `io/read-line`, `io/read-many`, `io/read-stdin`, `io/print-error`, `io/println-error`. Legacy names remain as silent aliases. Generic/polymorphic functions (`map`, `filter`, `foldl`, `length`, `append`, etc.) intentionally left un-namespaced.
- **Shebang support** — `#!/usr/bin/env sema` lines are ignored in source files.
- **`sys/sema-home`** — builtin returning the Sema home directory path.
- **"Did you mean?" suggestions** — unbound variable errors now suggest similar names using Levenshtein distance (threshold: 1/3 name length, max 3 suggestions). Searches both the current environment and a curated map of ~35 veteran hints from other Lisp dialects.
- **Veteran hints** — typing names from other dialects (e.g., `setq`, `funcall`, `loop`, `while`, `call/cc`) triggers targeted advice pointing to the Sema equivalent, before falling back to fuzzy matching.
- **Silent aliases for special forms** — `defn` (defun), `progn` (begin) are now accepted as silent aliases to support muscle memory from Clojure and Common Lisp.
- **Silent aliases for stdlib functions** — `mapcar` (map), `fold` (foldl), `some?`/`any?` (any), `every?` (every), `string-join`/`string-split`/`string-trim` (string/join, string/split, string/trim), `make-string` (string/repeat), `string-upcase`/`string-downcase` (string/upper, string/lower), `hash-map?` (map?), `hash-ref` (get), `type-of` (type).
- **REPL `,type` command** — evaluates an expression and displays its type (uses record tags for records).
- **REPL `,time` command** — evaluates an expression, prints the result, and displays elapsed execution time.
- **REPL `,doc` command** — displays binding information: whether it is a `native-fn`, `special form`, or `lambda` (including parameter lists).
- **REPL shadowing warnings** — `define` and `set!` now warn when shadowing a built-in native function.
- **REPL history search** — Ctrl-R reverse search through REPL history.
- **Prelude macros** — `when-let`, `if-let` for conditional binding.
- **Debug helpers** — `type` (value type as keyword), `spy` (labeled debug print to stderr), `time` (measure thunk execution time).
- **`sema completions --install`** — auto-installs shell completions to the standard location for Zsh, Bash, Fish, and Elvish. One command instead of manual mkdir + redirect.
- **`sema pkg init` scaffolds `package.sema`** — creates both `sema.toml` (with `entrypoint` and `description` fields) and a starter `package.sema` file.
- **`sema pkg add` auto-creates `sema.toml`** — no longer requires `sema pkg init` first; the manifest is created on-demand when adding the first dependency.

### Performance

- **13 new VM intrinsic opcodes** — `car`/`first`, `cdr`/`rest`, `cons`, `null?`, `pair?`, `list?`, `number?`, `string?`, `symbol?`, `length`, `append` (2-arg), `get` (2-arg), `contains?` (2-arg) compiled as inline opcodes, eliminating global hash lookup, `Rc` downcast, and argument allocation. Total intrinsified operations: 23. **deriv: 1,123ms → 879ms (1.28×), closure-storm: 1,135ms → 1,029ms (1.10×).**
- **Constant folding optimizer** — new `optimize.rs` pass between lowering and resolution. Folds constant arithmetic, comparisons, boolean ops, `if`/`and`/`or` with constant tests, and dead constants in `begin` blocks.
- **Docker image optimization** — reduced from ~100MB to 11.5MB.

### Changed

- **Replaced hand-rolled CRC32 with `crc32fast`** — switched archive checksum computation to the SIMD-accelerated `crc32fast` crate, removing two duplicate implementations.
- **Package entrypoint renamed** — default package entrypoint changed from `mod.sema` to `package.sema` across resolution logic, CLI discovery, and documentation.
- **Consolidated JSON module** — unified 4 duplicated JSON `Value`↔`serde_json` conversions into canonical `sema-core::json` module (`value_to_json`, `value_to_json_lossy`, `json_to_value`, `key_to_string`). All crates now use the shared implementation.

### Fixed

- **Colorized error output** — errors now display with ANSI colors: red-bold "Error:" prefix, cyan "hint:", yellow "note:", dim stack traces. Includes TTY detection and `NO_COLOR` environment variable support.
- **Source line snippets in errors** — Reader and Eval errors now show Rust-style source context with `-->` location markers and `^` caret pointers.
- **Type errors show offending values** — type errors now display the actual value, e.g., `expected string, got integer (42)`, with 40-character truncation for large values.
- **Arity errors show call context** — arity mismatch errors now include a `note: in: (expr...)` showing the original call form.
- **Stack overflow hints** — "maximum eval depth exceeded" errors now suggest checking for infinite recursion, using TCO, or the `do` form.
- **Mismatched bracket detection** — the reader now specifically detects and reports mismatched bracket types (e.g., `[1 2 3)`) with helpful hints.
- **VM match guard fallthrough** — fixed bytecode compiler bug where match clauses with guards returned nil instead of falling through to the next clause when the pattern itself failed to match.
- **Constant folding division semantics** — `(/ 3 2)` now correctly folds to `1.5` instead of `1`, matching VM runtime behavior.
- **VM prompt/message parity** — prompt and message special forms now build values directly instead of delegating, matching tree-walker output.
- **`value_to_json_lossy` recursion** — fixed to properly traverse nested structures so NaN values inside maps/lists become `null` locally instead of stringifying the entire structure.
- **VFS package import resolution** — VFS is now checked before filesystem resolution, allowing bundled executables to resolve embedded package imports. Transitive imports within packages resolve correctly via synthetic `__entry__` path tracking. Package VFS keys use portable relative paths instead of absolute filesystem paths.
- **VFS thread safety** — VFS backend switched from `RwLock<Option<...>>` to `OnceLock`, eliminating locking overhead on reads, preventing lock poisoning, and enforcing write-once semantics.
- **Git checkout in package manager** — removed erroneous `--` separator that caused refs to be interpreted as file paths.

### Documentation

- **Formatter docs** — dedicated `formatter.md` page covering usage, configuration, formatting rules, and decorative alignment. CLI reference updated with `sema fmt` section.
- **Package manager guide** — new documentation page covering `sema pkg` commands, `sema.toml` manifest format, and package authoring.
- **TOML stdlib reference** — new documentation page for `toml/decode` and `toml/encode`.
- **Prompt & conversation docs** — restructured `prompts.md` and `conversations.md` with workflow examples and accurate API descriptions.
- **Static file serving docs** — documented `http/file` and `:static` route support in web server reference.
- **KV store reference** — expanded with implementation details and examples.
- **`sema compile` vs `sema build` clarification** — added info callout to CLI docs explaining that `sema compile` does not bundle dependencies. Updated executable format docs with VFS path convention examples for git-style and registry packages.
- **Sema syntax highlighting** — custom Shiki grammar for VitePress and updated TextMate grammar.
- **Performance roadmap** — tiered optimization plan with measured results and status tracking.
- **Feature comparison matrix** — Sema vs SBCL, Racket, Guile, Chez, Clojure, Janet, Fennel.
- **Web server docs** — routing, middleware patterns, SSE/WebSocket examples.
- **Updated getting started** — destructuring, match, and modern syntax examples.

### Internal

- **Dual-eval test infrastructure** — `dual_eval_tests!` and `dual_eval_error_tests!` macros for testing both tree-walker and VM in a single test definition.
- **Playground improvements** — draggable splitters, VFS explorer integration, file upload, example reorganization, CSS tooltips on all controls, VFS backend toggle moved to Files panel.
- **CI improvements** — example and bytecode smoke tests, VM examples smoke test.

## 1.10.0

### Added

- **JavaScript embedding library (`@sema-lang/sema`)** — full-featured npm package for embedding Sema in web applications. Wraps the WASM core (`@sema-lang/sema-wasm`) with a high-level TypeScript API: `SemaInstance.create()`, `eval()`, `evalVM()`, virtual filesystem access, and output capture.
- **Pluggable VFS backends** — the WASM virtual filesystem now supports swappable storage backends: `MemoryBackend` (ephemeral), `LocalStorageBackend`, `SessionStorageBackend`, and `IndexedDBBackend` (production-grade persistence with configurable DB/store names).
- **VFS demo playground** — interactive demo at `playground/vfs-demo/` showcasing all 4 VFS backends with live backend swapping.
- **JS embedding docs** — new "Embedding in JavaScript" page on sema-lang.com with installation, API reference, VFS persistence guide, and framework integration examples.
- **npm publish CI workflow** — GitHub Actions workflow using Trusted Publishing (OIDC provenance) for publishing `@sema-lang/sema-wasm` and `@sema-lang/sema` to npm.

### Performance

- **COW map accessors** — zero-refcount-bump fast paths for `assoc`, `dissoc`, `map-get`, `hashmap/assoc` that mutate in place when the map has a single owner, avoiding clone overhead.
- **Trampoline eval loop** — `call_value` lambda results now run through the trampoline loop, enabling proper TCO for indirect calls.
- **VM stack drain** — replaced `to_vec()` + `truncate()` with direct `drain()` for call argument collection, eliminating an allocation per call.
- **`fold-lines` fast path** — native function calls in `fold-lines` now use the fast-path dispatch, enabling COW optimizations for line-by-line processing.
- **`list/unique` BTreeSet** — switched from O(n²) seen-list to O(n log n) BTreeSet for deduplication.

### Changed

- **WASM stack size** — increased from 5 MB to 16 MB to support deeply recursive programs in the browser.

## 1.9.0

### Performance

- **VM intrinsic recognition** — the bytecode compiler now recognizes calls to common builtins (`+`, `-`, `*`, `/`, `<`, `>`, `<=`, `>=`, `=`, `not`) and emits specialized inline opcodes instead of `CallGlobal`. This eliminates global hash lookup, `Rc` downcast, argument `Vec` allocation, and function pointer dispatch for the most frequent operations. **TAK benchmark: 4,352ms → 1,250ms (−71%). Upvalue-counter: 1,232ms → 450ms (−63%).** The `*Int` opcodes include NaN-boxed small-int fast paths that operate directly on raw `u64` bits without constructing a `Value`.
- **Peephole optimization: `(if (not X) ...)`** — the compiler pattern-matches `(if (not expr) then else)` and emits `JumpIfTrue` instead of `Not` + `JumpIfFalse`, saving one instruction per branch.
- **1BRC benchmark re-run** — all 15 Lisp dialect benchmarks re-run in Docker with Sema VM (`--vm`) included. VM result: 23.1s (11.2x vs SBCL), a 2× speedup over the tree-walker (46.3s). Natively: ~15.9s, competitive with Janet and Guile.

### Fixed

- **VM division semantics** — `vm_div` now returns float results for non-whole integer divisions (e.g., `(/ 7 2)` → `3.5`), matching the stdlib `div` function.
- **VM equality semantics** — `vm_eq` now handles mixed int/float comparison correctly (e.g., `(= 1 1.0)` → `#t`), matching the stdlib `eq` function.
- **OpenAI embedding fallback** — configuring an OpenAI embedding model no longer overwrites the chat provider setting.
- **Path denial error messages** — improved error messages when `--allowed-paths` blocks a file operation.

### Added

- **Span end positions** — `Span` now tracks `end_line` and `end_col` in addition to start positions, enabling precise range highlighting in future tooling (LSP, error reporting). Added `Span::to()` and `Span::with_end()` convenience constructors.
- **Stack traces on unbound variable errors** — the tree-walker now attaches a call stack trace to unbound variable errors for easier debugging.
- **Scoped LLM CLI flags** — CLI flags and environment variables for LLM providers are now scoped to chat vs embeddings, allowing independent configuration of each.

### Internal

- **Named constants** — replaced magic numbers across VM and value system with named constants.
- **Exported `SPECIAL_FORM_NAMES`** — canonical list of special form names exported from `sema-eval` for use by tooling.
- **`make deploy`** — combined website and playground deployment target.

## 1.8.0

### Added

- **Path sandboxing (`--allowed-paths`)** — restrict file operations to specific directories. Paths are canonicalized and lexically normalized to prevent traversal attacks (`../../etc/passwd`). Works with all file functions (`file/read`, `file/write`, `file/list`, `kv/open`, `pdf/*`, etc.) and composes with `--sandbox`. Embedding API: `Interpreter::builder().with_allowed_paths(vec![...])`.
- **WASM VFS quotas** — the browser playground virtual filesystem now enforces limits: 1 MB per file, 16 MB total, 256 files max. Prevents runaway memory usage from scripts.
- **VM compiler depth limit** — the bytecode compiler, resolver, and lowering passes now enforce a recursion depth limit (256), preventing stack overflows from deeply nested expressions. Uses RAII guard for panic-safe cleanup.
- **Benchmarks README** — `benchmarks/README.md` documents how to generate test data and run tree-walker vs VM comparisons.

### Changed

- **Benchmark data files** moved from repo root to `benchmarks/data/` (gitignored). All doc references updated.

### Security

- **Fixed path traversal bypass** — `check_path` fallback for nonexistent paths now lexically normalizes `..` segments before the `starts_with` check, closing a bypass where `allowed/nonexistent/../../escape.txt` could escape the allowed directory.
- **Fixed WASM VFS quota bypass** — `file/write-lines` was missing quota enforcement and `VFS_TOTAL_BYTES` tracking. All VFS mutators now use saturating arithmetic to prevent underflow.

## 1.7.0

### Added

- **Bytecode serialization (`.semac`)** — compile Sema source to a binary bytecode format for faster loading and source-free distribution. The format uses a 24-byte header with magic number `\x00SEM`, a deduplicated string table, function table, and main chunk section. See [Bytecode File Format](https://sema-lang.com/docs/internals/bytecode-format.html) for the full spec.
- **`sema compile` subcommand** — compile `.sema` source files to `.semac` bytecode. Supports `-o` for custom output path and `--check` for validation without execution.
- **`sema disasm` subcommand** — disassemble `.semac` files to human-readable text or structured JSON (`--json`).
- **Auto-detect `.semac` files** — running `sema script.semac` automatically detects the magic number and executes via the VM, no `--vm` flag needed.
- **Embedding API: `load_file` and `preload_module`** — `Interpreter::load_file("prelude.sema")` evaluates a file with definitions persisting in the global environment. `Interpreter::preload_module("name", source)` caches a module so `(import "name")` resolves without disk access.
- **Tree-sitter grammar** — full `tree-sitter-sema` grammar with external scanner for nestable block comments, 46 tests across 5 categories. Published to `helgesverre/tree-sitter-sema` mirror repo.
- **Zed editor extension** — syntax highlighting, Go to Symbol (`define`, `defun`, `defmacro`, `defagent`, `deftool`), auto-indentation, bracket matching, and "Run Sema File" task.
- **Homebrew tap** — `brew install helgesverre/tap/sema-lang`.
- **cargo-dist** — automated multi-platform binary releases for Linux (x86_64/aarch64), macOS (Intel/Silicon), and Windows.
- **`llms.txt` and `llms-full.txt`** — LLM-friendly documentation index and full concatenated docs for context ingestion.
- **Smoke test suite** — `make smoke-bytecode` runs all 66 examples through compile → disasm → run (65/66 pass).
- **Link checker CI** — lychee-based link checking workflow and `make lint-links` target.

### Performance

- **VM dispatch loop restructuring** — two-level loop with cached frame locals, raw pointer bytecode reads, direct u8 matching, and deferred PC writeback.
- **Lazy upvalue allocation** — `open_upvalues` deferred until `MakeClosure` actually captures a local, eliminating heap allocation for non-capturing recursive functions.
- **Rc avoidance in call dispatch** — NaN-boxed tag peek (`raw_tag()`, `as_native_fn_ref()`) identifies callables without Rc refcount bumps. Eliminates 60M+ refcount operations on `tak` benchmark (31.8M calls).
- **Specialized opcodes `LoadLocal0..3`, `StoreLocal0..3`** — single-byte zero-operand instructions for the first four local variable load/store slots, eliminating 2-byte operand decode.
- **Fused `CallGlobal` opcode** — combines `LOAD_GLOBAL` + `CALL` into a single instruction for non-tail calls to global functions. Avoids pushing/popping the function value on the stack and uses a direct call path (`call_vm_closure_direct`) that skips the function-slot convention entirely.
- **Global lookup cache** — 16-entry direct-mapped cache with versioned `Env`, avoiding `RefCell` borrow and hashmap lookup on hot global reads.
- **Raw stack operations for integer arithmetic** — `AddInt`, `SubInt`, `MulInt`, `LtInt`, `EqInt` operate directly on raw u64 bits, bypassing Clone/Drop.
- **Benchmark results**: `tak` 9% faster (4.77s → 4.35s), `deriv` 6% faster (1.53s → 1.45s), `upvalue-counter` 15% faster (1.44s → 1.23s). VM remains 2–4× faster than tree-walker across all benchmarks.

### Security

- **Bytecode hardening** — safe Spur conversion (no unsafe transmute), section boundary enforcement, recursion depth limits (128), DoS allocation limits, operand bounds validation, reserved header field checks, string table index 0 validation, section payload consumption verification.

### Documentation

- **CLI reference** — documented `compile`, `disasm`, `--vm`, `--check`, `--json` flags.
- **Bytecode format spec** — updated status from "Design Phase" to "Implemented (Alpha)".
- **OG social preview images** — branded images for website, playground, and GitHub.
- **Editor support** — updated Helix config for native tree-sitter-sema grammar; documented Zed extension.

### Internal

- **crates.io publish workflow** — automated publishing of all 7 workspace crates in dependency order on version tag push.
- **Subtree split CI** — auto-syncs `editors/tree-sitter-sema/` to mirror repo on push to main.
- **Test coverage** — 36+ new unit/integration tests for error types, LLM types, JSON, KV, bytevectors, and bytecode serialization (37 serialization tests).

## 1.6.0

### Added

- **Pretty-printing** — `pprint` builtin and `pretty_print(value, max_width)` in `sema-core`. Smart line-breaking for nested maps/lists with 2-character indentation. Used by REPL and playground for result display.
- **Context module** (15 functions) — ambient key-value context that flows through execution: `context/set`, `context/get`, `context/has?`, `context/remove`, `context/pull`, `context/all`, `context/merge`, `context/clear`, `context/with` (scoped overrides), `context/push`, `context/stack`, `context/pop` (named stacks), `context/set-hidden`, `context/get-hidden`, `context/has-hidden?`. Context auto-appends to `log/info`, `log/warn`, `log/error` output.
- **PDF processing module** (4 functions) — `pdf/extract-text`, `pdf/extract-text-pages`, `pdf/page-count`, `pdf/metadata`. Pure-Rust via `pdf-extract` and `lopdf` crates, sandboxed under `FS_READ`.
- **21 new string functions** — `string/after`, `string/after-last`, `string/before`, `string/before-last`, `string/between`, `string/chop-start`, `string/chop-end`, `string/ensure-start`, `string/ensure-end`, `string/replace-first`, `string/replace-last`, `string/remove`, `string/take`, `string/snake-case`, `string/kebab-case`, `string/camel-case`, `string/pascal-case`, `string/headline`, `string/words`, `string/wrap`, `string/unwrap`.
- **Text utilities** — `text/excerpt` (snippet extraction around a search term with omission markers), `text/normalize-newlines` (convert `\r\n`/`\r` to `\n`).
- **Async HTTP in WASM playground** — `http/get`, `http/post`, `http/put`, `http/delete`, `http/request` now work in the browser playground via a replay-with-cache strategy (uses browser `fetch()` API).
- **`check_arity!` macro** — reduces boilerplate in stdlib function implementations.

### Changed

- **WASM stack tuning** — `MAX_EVAL_DEPTH` lowered to 256 for `wasm32` targets; `.cargo/config.toml` sets 64MB WASM linear memory stack.
- **Stdlib function count** — increased from ~370 to ~460+ registered functions.

### Internal

- **Website docs** — added documentation pages for Context, PDF processing, Playground & WASM HTTP support, and 21 new string functions. Updated stdlib index and quick reference tables.

## 1.5.0

### Breaking

- **`llm/with-budget` demoted from special form to function** — now takes a thunk like the other `llm/with-*` functions: `(llm/with-budget {:max-cost-usd 0.50} (lambda () ...))` instead of `(with-budget {:max-cost-usd 0.50} body...)`.

### Added

- **LLM pipeline & resilience primitives** — `llm/with-cache`, `llm/with-budget`, `llm/with-rate-limit`, `llm/with-fallback`, `llm/cache-stats`, `llm/cache-clear`, `llm/cache-key` for response caching, cost limits, rate limiting, and provider fallback chains.
- **LLM utility functions** — `llm/compare`, `llm/summarize`, `llm/token-count`, `llm/token-estimate`, `llm/default-provider`, `llm/providers`.
- **Vision support** — `llm/extract-from-image` for vision-based structured data extraction.
- **Vector store** — in-memory vector store with `vector-store/create`, `vector-store/add`, `vector-store/search`, `vector-store/delete`, `vector-store/count`, `vector-store/save`, `vector-store/open`, and vector math functions (`vector/cosine-similarity`, `vector/dot-product`, `vector/distance`, `vector/normalize`, `embedding/list->embedding`).
- **Text processing module** (15 functions) — `text/chunk`, `text/chunk-by-separator`, `text/split-sentences`, `text/clean-whitespace`, `text/strip-html`, `text/truncate`, `text/word-count`, `text/trim-indent`, `prompt/template`, `prompt/render`, `document/create`, `document/text`, `document/metadata`, `document/chunk`.
- **Key-value store** (6 functions) — persistent JSON-backed store with `kv/open`, `kv/set`, `kv/get`, `kv/delete`, `kv/keys`, `kv/close`. Sandboxed under `FS_WRITE`.
- **`retry` function** — exponential backoff retry with configurable `:max-attempts`, `:base-delay-ms`, and `:backoff` multiplier.
- **New examples** — `examples/llm/test-pipeline.sema`, `test-text-tools.sema`, `test-vector-store.sema`, `test-kv-store.sema` showcasing the new primitives.

### Changed

- **Playground build system** — examples are now separate `.sema` files in `playground/examples/` (7 categories, 46 files), injected at build time via an esbuild-based build script (`playground/build.mjs`). Replaced 2,351 lines of inline JS with a clean file-per-example structure.
- **Special forms reorganized** — sorted into logical groups (Core language, Modules, LLM primitives) with alphabetical ordering within each group.

### Internal

- **Website docs** — added documentation pages for caching, resilience, vector stores, KV stores, text processing, embeddings, and cost management.
- **Makefile** — `playground-build` now runs `node build.mjs` after wasm-pack.

## 1.4.0

### Changed

- **NaN-boxed Value type** — `Value` is now an 8-byte NaN-boxed `struct Value(u64)` instead of a 24-byte enum. All values are encoded in IEEE 754 quiet NaN payload space:
  - **Immediates** (zero heap allocation): Nil, Bool, Char, Symbol(`Spur`), Keyword(`Spur`), small integers (±17.5 trillion range)
  - **Heap types**: `Rc<T>` pointer stored in 45-bit payload (pointer >> 3, using 8-byte alignment)
  - **Floats**: stored as raw `f64` bits with canonical quiet NaN for NaN values
  - Pattern matching uses `val.view()` → `ValueView` enum; direct accessors (`as_int()`, `as_str()`, etc.) still work
  - VM mode sees **8-12% speedup** from better cache locality; tree-walker sees 9-16% regression from `view()` overhead (acceptable — VM is the future execution path)
  - Memory (RSS) reduced ~5-10% across all benchmarks

### Fixed

- **Dangling pointer UB in `as_bytevector()`/`as_record()`** — `borrow_rc()` created a stack-local `ManuallyDrop<Rc<T>>` and returned a reference into it. Fixed to use `borrow_ref()` directly.
- **Clippy lints for Rust 1.93** — fixed `manual_div_ceil` and `doc_overindented_list_items` warnings in `sema-wasm`.

### Internal

- **VM dispatch loop optimization** — tightened the main `run()` loop and fixed a bug in `call_vm_closure` argument copying.
- **Cross-language benchmark programs** — added Janet and Steel equivalents of `tak` and `nqueens` benchmarks for comparing against other Lisp implementations.
- **VM performance roadmap** — `docs/plans/2026-02-17-vm-performance-roadmap.md` analyzing the 7.8x gap vs Janet with 6-phase optimization plan.

## 1.3.0

### Added

- **Bytecode VM (preview)** — full bytecode compiler and virtual machine, opt-in via `--vm` CLI flag. The VM compiles Sema source through macro expansion → CoreExpr lowering → slot resolution → bytecode compilation → VM execution. Passes 173 unit tests, 130 integration tests, and all 44 examples. Key features:
  - **Same-VM closure execution** — VM closures carry an opaque payload on `NativeFn`; calling a closure pushes a `CallFrame` on the same VM instead of creating a fresh `VM::new()`, eliminating native stack growth.
  - **True tail-call optimization** — `tail_call_vm_closure` reuses the current frame, enabling 100K+ depth tail recursion.
  - **Named-let desugaring** — named `let` is desugared to `letrec` + `lambda` in the lowering pass, simplifying the compiler and fixing self-reference injection bugs.
  - **`delay` lowered to thunk** — `delay` compiles to a zero-arg lambda that captures the lexical environment, ensuring delayed expressions see VM locals.
  - **NativeFn fallback interop** — closures passed to stdlib higher-order functions (map, filter, etc.) go through a NativeFn wrapper, maintaining compatibility with `sema-stdlib` which depends on `sema-core`, not `sema-vm`.
- **New crate: `sema-vm`** — bytecode compiler, resolver, and stack-based virtual machine. Dependency flow: `sema-core ← sema-reader ← sema-vm ← sema-eval`.

### Fixed (VM)

- **Self-ref injection corrupting locals** — `make_closure` no longer writes NativeFn self-references into local slots for all named functions; named-let desugaring eliminates the issue entirely.
- **Missing arity checking** — NativeFn wrapper now performs strict arity validation instead of silently filling missing args with Nil.
- **Recursive inner define** — resolver allocates local slots before resolving RHS, fixing `(define (f) (define (g) (g)) (g))`.
- **`delay`/`force` not capturing lexical vars** — `delay` now lowers to a zero-arg lambda thunk that captures the lexical environment.
- **`__vm-import` selective import** — selective names list symbols are now spread individually in the reconstructed import form.

## 1.2.2

### Internal

- **Lambda/Macro params use interned `Spur` handles** — `Lambda.params`, `Lambda.rest_param`, `Lambda.name`, and the corresponding `Macro` fields changed from `String` to `Spur` (interned u32 handles). Parameter names are now interned once at lambda creation time instead of on every function call. This is a structural change in preparation for the bytecode VM, where the compiler needs `Spur` param names for local slot metadata.

## 1.2.1

### Internal

- **Eliminated mini-eval** — deleted the 620-line duplicated evaluator from `sema-stdlib/src/list.rs`. All stdlib higher-order functions (`map`, `filter`, `foldl`, `sort-by`, etc.) and file streaming functions (`file/fold-lines`, `file/for-each-line`) now call through the real evaluator via a callback architecture in `sema-core`. Net change: **-751 lines**.
- **Callback architecture** — `sema-core` provides thread-local `eval_callback` and `call_callback` functions, registered by `sema-eval` during interpreter initialization. This replaces the mini-eval while preserving the dependency constraint (`sema-stdlib` cannot depend on `sema-eval`).
- **Evaluator fast-path optimizations** — self-evaluating forms (Int, Float, String, Symbol, etc.) now skip depth tracking, step counting, and trampoline setup entirely. Deferred cloning in the trampoline avoids unnecessary `Value::clone()` and `Env::clone()` on non-TCO calls. Thread-local shared `EvalContext` eliminates per-call allocations in stdlib callbacks.
- **Public `call_value` API** — new function in `sema-eval` for calling any callable `Value` (Lambda, NativeFn, Keyword) with evaluated arguments, used by stdlib and LLM builtins.

## 1.2.0

### Added

- **`--sandbox` CLI flag** — restrict dangerous operations at runtime. Supports capability groups (`shell`, `fs-read`, `fs-write`, `network`, `env-read`, `env-write`, `process`, `llm`), presets (`--sandbox=strict`, `--sandbox=all`), and comma-separated denylists (`--sandbox=no-shell,no-network`). Sandboxed functions remain registered but return `PermissionDenied` errors when invoked.
- **`Sandbox` / `Caps` embedding API** — `InterpreterBuilder::with_sandbox(Sandbox::deny(Caps::SHELL.union(Caps::NETWORK)))` for fine-grained control when embedding Sema in Rust applications.
- **`PermissionDenied` error variant** — new structured error type for sandbox violations, catchable with `try`/`catch`.
- **REPL tab completion** — tab-complete built-in function names, special forms, user-defined bindings, and REPL commands. Powered by rustyline's `Completer` trait.
- **`,builtins` REPL command** — list all built-in function names, sorted alphabetically.
- **`llm/extract` schema validation** — new `:validate true` option checks that extracted data matches the schema (key presence and type matching).
- **`llm/extract` retry on mismatch** — new `:retries N` option re-sends the request when validation fails, feeding errors back to the LLM.

### Editor Support

- **VS Code** — TextMate grammar extension with syntax highlighting, bracket matching, comment toggling, and indentation support.
- **Vim / Neovim** — Vimscript plugin with syntax highlighting, filetype detection, and Lisp-aware indentation (`lispwords`).
- **Emacs** — `sema-mode` major mode with syntax highlighting, buffer-local indentation, REPL integration, imenu, and electric pairs.
- **Helix** — tree-sitter highlight queries (on Scheme grammar), text objects, and indentation support.
- All four editors highlight the full standard library (350+ functions), special forms, keyword literals, character literals, LLM primitives, and threading macros.

### Documentation

- **Sandbox docs** — new [CLI sandbox reference](https://sema-lang.com/docs/cli.html#sandbox) and updated [embedding guide](https://sema-lang.com/docs/embedding.html) with sandbox examples.
- **Editor support page** — new [sema-lang.com/docs/editors](https://sema-lang.com/docs/editors.html) with installation instructions for all four editors.
- **Shell completions page** — new [sema-lang.com/docs/shell-completions](https://sema-lang.com/docs/shell-completions.html) with setup instructions for bash, zsh, fish, elvish, and PowerShell.
- **Architecture decisions** — new `docs/decisions.md` documenting naming conventions, Rc cycle behavior, sandbox system, evaluator callback architecture, package system plans, and LSP roadmap.
- **LSP server design** — new `docs/plans/2026-02-16-lsp-server.md` with 4-phase implementation plan using `tower-lsp`.
- **String docs reorganized** — `string/` namespaced functions now lead; legacy Scheme names grouped under "Scheme Compatibility Aliases".

## 1.1.0

### Added

- **`llm/define-provider`** — define LLM providers entirely in Sema code. The `:complete` function receives a request map (`:model`, `:messages`, `:max-tokens`, `:temperature`, `:system`, `:tools`, `:stop-sequences`) and returns a string or a response map with `:content`, `:usage`, `:tool-calls`, and `:stop-reason`. Supports closures, error propagation via `try`/`catch`, and tool-calling agents.
- **OpenAI-compatible provider fallback** — `llm/configure` with any unknown provider name plus `:api-key` and `:base-url` now registers it as an OpenAI-compatible endpoint. Works with Together AI, Azure OpenAI, Fireworks, vLLM, LiteLLM, and any other OpenAI-compatible service.
- **Tool-call responses from Lisp providers** — Lisp-defined providers can return `:tool-calls` in their response maps, enabling tool-calling agents to work with custom providers.

## 1.0.1

### Improved

- **Structured error messages** — errors now support `.with_hint()` and `.with_note()` for actionable suggestions and context. Reader errors show human-readable token names instead of Rust debug format (e.g. `expected \`)\`, got \`]\``instead of`RParen`/`RBracket`).
- **Better error spans** — unterminated lists/vectors/maps now point to the opening delimiter instead of `0:0`.
- **Contextual hints on common errors** — unmatched delimiters, prefix operators without expressions (`'`, `` ` ``, `,`, `,@`), "not callable" errors, and bare `#` all include actionable hints.

### Changed

- **README rewritten** — leads with LLM features (coding agent example) instead of generic Lisp reference. Slimmed from ~1000 lines to ~220, deferring full reference to [sema-lang.com/docs](https://sema-lang.com/docs/).

### Added

- **Favicon** — SVG favicon for both the website and playground.
- **SEO meta tags** — Open Graph and Twitter card tags on both the website and playground.
- **Playground link** — added to website navbar.
- **Playground syntax highlighting** — state-machine tokenizer highlighting keywords, `:keyword` literals, strings, comments, numbers, booleans, and parentheses. Covers all 36 special forms, threading macros, and LLM primitives.

### Fixed

- Suppressed unused `ctx` warning in WASM `with-budget` path.

## 1.0.0

### Changed

- **Explicit `EvalContext`** — all thread-local eval state replaced with an `EvalContext` struct threaded through the evaluator. Multiple independent `Interpreter` instances per thread are now possible.
- **`NativeFn` signature** — now takes `(&EvalContext, &[Value])` with `simple`/`with_ctx` constructors.
- **`EvalCallback` in sema-llm** — updated to accept `&EvalContext`.

### Added

- `EvalContext` defined in `sema-core/src/context.rs`, owned by `Interpreter`.
- `InterpreterBuilder` defaults: `stdlib=true`, `llm=true`.

### Fixed

- Stale counts in docs: 39 special forms (was 33), 19 modules (was 17).

## 0.9.1

### Added

- **`string->float`** — new builtin for direct string-to-float conversion, avoiding the `(float (string->number ...))` roundtrip.

### Performance

- **`vector` in mini-eval** — `(vector ...)` calls now bypass the full trampoline evaluator in hot paths.
- **`string->float` in mini-eval** — fast-path evaluation for `string->float` in the mini-evaluator.
- **`let*` flattening** — using `let*` instead of nested `let` reduces environment allocations (3 per iteration → 1 in the 1BRC benchmark).
- **1BRC benchmark: 12.6s → 9.6s native** (24% faster), 17.9s → 15.4s under Docker emulation (14% faster).

## 0.9.0

### Added

- **Dynamic LLM pricing** — pricing data is now fetched from [llm-prices.com](https://www.llm-prices.com) during `(llm/auto-configure)` and cached at `~/.sema/pricing-cache.json`. Falls back to built-in estimates when offline. Custom pricing via `(llm/set-pricing)` always takes priority.
- **`llm/pricing-status`** — new builtin to inspect which pricing source is active and when it was last updated.
- **WASM playground** — browser-based Sema interpreter with categorized examples and file tree sidebar.

### Performance

- **Env bindings switched from `BTreeMap` to `hashbrown::HashMap`** — variable lookups are now O(1) amortized instead of O(log n), significantly improving performance on compute-heavy code.
- **Pre-interned special form symbols** — `else`, `catch`, and `export` symbols in `cond`/`try`/`case`/`module` are now compared as integer Spurs instead of allocating strings via `resolve()`.
- **Deferred `CallFrame` file allocation** — `CallFrame.file` now stores `PathBuf` directly instead of eagerly converting to `String` on every function call; string conversion only happens when formatting stack traces (on errors).
- **Lambda self-reference via `Rc::clone`** — recursive named lambdas no longer reconstruct the entire `Lambda` struct (params, body, env) on every call; they reuse the existing `Rc<Lambda>`.
- **Allocation-free `Display` for `Value`** — `Symbol`, `Keyword`, and `Record` display now use `with_resolved()` (borrows `&str`) instead of `resolve()` (allocates `String`).
- **Step-limit check hoisted out of trampoline loop** — `EVAL_STEP_LIMIT` TLS read moved before the loop so it's read once per eval instead of every iteration.
- **Optimized release profile** — added `lto = "thin"`, `codegen-units = 1`, `panic = "abort"` for faster release binaries; separate `release-with-debug` profile for profiling.

### Fixed

- **Unicode-safe string operations** — `string-length`, `substring`, `length`, and `count` now count characters (Unicode scalar values) instead of bytes. `string/pad-left` and `string/pad-right` use character width for padding. Previously, `(string-length "héllo")` returned 6 (bytes); now it correctly returns 5 (characters). `substring` no longer panics on multi-byte character boundaries.
- **Display panic on multi-byte strings** — Fixed `truncate` in `Value::Message` display to use character-based truncation instead of byte slicing, which could panic on messages containing emoji or non-ASCII text.
- **HashMap support in map operations** — `dissoc`, `merge`, `map/entries`, `map/map-vals`, `map/filter`, `map/select-keys`, `map/map-keys`, and `map/update` now accept both sorted maps and hashmaps, preserving the input type. Previously these functions only worked on sorted maps.
- **Stale Groq pricing** — Groq models are no longer hardcoded as free ($0.00); updated to current estimates.
- **Budget enforcement with unknown pricing** — now warns once instead of silently skipping cost tracking when pricing is unavailable for a model.

## 0.8.0

### Added

- **Embedding API** — `sema` crate now exposes a library with `Interpreter`, `InterpreterBuilder`, and `register_fn()` for embedding Sema as a scripting engine in Rust applications. Builder toggles for stdlib (`with_stdlib`) and LLM (`with_llm`) with sensible defaults.
- **Persistent defines** — `eval_str_in_global` / `eval_in_global` methods on the evaluator so that `define` persists across multiple eval calls (used by the embedding API).
- **Embedding documentation** — new docs page with quick start, builder config, native function registration, a data pipeline example, and threading model notes.

### Fixed

- **Integer overflow panics** — stdlib arithmetic (`+`, `-`, `*`), `abs`, `pow`, `math/quotient`, `math/gcd`, `math/lcm` now use wrapping operations instead of panicking on overflow.
- **"No global state" claim** — removed misleading claim from README and docs; Sema uses a thread-local string interner.

## 0.7.0

### Added

- **String escape sequences** — R7RS-style `\x<hex>;` hex escapes, `\uNNNN` (4-digit), `\UNNNNNNNN` (8-digit) Unicode escapes, and `\0` null escape in string literals. Enables producing any Unicode character including ESC (`\x1B;`) for ANSI terminal codes.
- **Agent message history** — `(agent/run agent msg {:messages history})` returns `{:response "..." :messages [...]}`, enabling multi-turn agent conversations with persistent message history.
- **VitePress documentation site** — Full documentation website with 30+ pages covering stdlib, LLM primitives, language reference, and CLI. All code examples verified against the interpreter.

### Fixed

- **Shell single-string commands** — `(shell "ls -la")` now correctly invokes the system shell for command parsing instead of treating the entire string as an executable name.
- **Tool argument ordering** — `deftool` handlers now receive arguments in lambda declaration order instead of alphabetical BTreeMap key order, fixing mismatches when parameter names aren't alphabetically sorted.

## 0.6.1

### Added

- **System introspection** — `sys/tty` (TTY device name), `sys/pid` (process ID), `sys/arch` (CPU architecture), `sys/os` (OS name), `sys/which` (find executable in PATH), `sys/elapsed` (monotonic nanosecond timer)

### Fixed

- `test_sys_interactive` no longer flaky in environments with a TTY attached

## 0.6.0

### Added

- **List operations** — `list/shuffle` (random reorder), `list/split-at` (split at index), `list/take-while` / `list/drop-while` (predicate-based prefix ops), `list/sum` (numeric sum), `list/min` / `list/max` (extrema), `list/pick` (random element), `list/repeat` / `make-list` (create n copies), `iota` (SRFI-1 integer sequence generator)
- **String operations** — `string/map` (map function over characters), `string/capitalize` (capitalize first letter), `string/reverse`, `string/title-case`
- **Math aliases** — `modulo` (alias for mod), `expt` (alias for pow), `ceiling` (alias for ceil), `truncate`
- **Type conversion** — `number->string`
- **11 new example programs** — Gabriel benchmarks, ASCII art, Perlin noise, Game of Life, lorem ipsum, maze generator, Mandelbrot set, and more
- **System introspection** — `sys/tty` (TTY device name), `sys/pid` (process ID), `sys/arch` (CPU architecture), `sys/os` (OS name), `sys/which` (find executable in PATH), `sys/elapsed` (monotonic nanosecond timer)

### Changed

- Stdlib builtin count increased from ~280 to ~350+ registered functions

## 0.5.0

### Added

- **Character comparison predicates** — R7RS `char=?`, `char<?`, `char>?`, `char<=?`, `char>=?` and case-insensitive `char-ci=?`, `char-ci<?`, `char-ci>?`, `char-ci<=?`, `char-ci>=?`.
- **`define-record-type`** — R7RS record types with constructors, type predicates, and field accessors. `record?` predicate. `type` returns record type name as keyword for records.
- **Bytevectors** — `Value::Bytevector` with `#u8(1 2 3)` reader syntax. `make-bytevector`, `bytevector`, `bytevector-length`, `bytevector-u8-ref`, `bytevector-u8-set!` (COW), `bytevector-copy`, `bytevector-append`, `bytevector->list`, `list->bytevector`, `utf8->string`, `string->utf8`, `bytevector?`.

## 0.4.0

### Added

- **Character type** — First-class `#\a` syntax with named characters (`#\space`, `#\newline`, `#\tab`, `#\return`, `#\nul`). `char?`, `char-alphabetic?`, `char-numeric?`, `char-whitespace?`, `char-upper-case?`, `char-lower-case?` predicates. `char-upcase`, `char-downcase` case conversion. `char->integer`, `integer->char`, `char->string`, `string->char`, `string->list`, `list->string` conversions.
- **Lazy evaluation** — `delay`/`force` with memoized promises. `promise?` and `promise-forced?` predicates. `force` on non-promise passes through (R7RS compatible).
- **Proper `do` loop** — R7RS `(do ((var init step) ...) (test result ...) body ...)` with parallel variable assignment. Replaces previous `do` alias for `begin`.
- **Car/cdr compositions** — 12 shortcut functions: `caar`, `cadr`, `cdar`, `cddr`, `caaar`, `caadr`, `cadar`, `caddr`, `cdaar`, `cdadr`, `cddar`, `cdddr`.
- **Association lists** — `assoc` now dual-purpose: `(assoc key alist)` for alist lookup, `(assoc map key val ...)` for map assoc. New `assq` and `assv` functions.

### Changed

- `string-ref` now returns `Value::Char` instead of a single-character string
- `string/chars` now returns a list of `Char` values instead of single-character strings
- `do` is no longer an alias for `begin` — it is now a proper Scheme iteration form

## 0.3.0

### Performance

- **String interning with `lasso`** — `Value::Symbol` and `Value::Keyword` now store `Spur` (u32 interned key) instead of `Rc<String>`. Symbol/keyword equality is O(1) integer comparison. `Env` bindings keyed by `Spur` for direct lookup without string allocation. Mini-eval special form dispatch uses pre-interned Spur constants — no string matching in hot path.
- **`hashbrown` HashMap variant** — New `Value::HashMap` type backed by `hashbrown::HashMap` with O(1) amortized lookups. `hashmap/new`, `hashmap/get`, `hashmap/assoc`, `hashmap/to-map`, `hashmap/keys`, `hashmap/contains?` builtins. Existing `get`, `assoc`, `keys`, `vals`, `contains?`, `count`, `empty?` also work on HashMaps. COW optimization (Rc::make_mut) applies to HashMap assoc.
- **SIMD byte search with `memchr`** — `string/split` uses SIMD-accelerated `memchr` for single-byte delimiter search.
- **1BRC benchmark: 1580ms → 1340ms** (15% faster for 1M rows)

### Added

- `Value::HashMap` data type — opt-in unordered hash map for performance-critical accumulation
- `hashmap/new`, `hashmap/get`, `hashmap/assoc`, `hashmap/to-map`, `hashmap/keys`, `hashmap/contains?` builtins
- `Hash` implementation for `Value` — enables use as `HashMap` keys
- `intern()`, `resolve()`, `with_resolved()` — string interner API in `sema-core`

### Changed

- `Value::Symbol` stores `Spur` (u32) instead of `Rc<String>` — **breaking if matching on inner type directly**
- `Value::Keyword` stores `Spur` (u32) instead of `Rc<String>` — **breaking if matching on inner type directly**
- `Env::bindings` uses `BTreeMap<Spur, Value>` instead of `BTreeMap<String, Value>`
- `as_symbol()` and `as_keyword()` now return `Option<String>` instead of `Option<&str>`

### Dependencies

- Added `lasso` 0.7 (string interning) to `sema-core`
- Added `hashbrown` 0.15 (fast HashMap) to `sema-core` and `sema-stdlib`
- Added `memchr` 2 (SIMD byte search) to `sema-stdlib`

## 0.2.1

### Performance

- **Optimized `file/fold-lines`** — reuses lambda env and moves accumulator (no Rc clone per line)
- **Optimized `file/for-each-line`** — reuses lambda env instead of creating a new one per line
- **Inlined hot-path builtins in mini-eval** — `assoc`, `get`, `nil?`, `+`, `=`, `min`, `max`, `first`, `nth`, `float`, `string/split`, `string->number` bypass Env lookup and NativeFn dispatch
- **Zero-clone `assoc`** — uses `Env::take` + `Rc::make_mut` to mutate maps in-place when refcount is 1
- **Added `Env::take()`** — removes and returns a binding from the current scope, enabling move semantics

### Internal

- Made `sema_eval_value` public in sema-stdlib for reuse by `file/fold-lines` and `file/for-each-line`

## 0.2.0

### Added

- **`defun` alias** — Common Lisp-style `(defun name (params) body)` as alias for `define`
- **`sema ast` subcommand** — Parse source and display AST as tree or JSON (`--json`)
- **Slash-namespaced LLM accessors** — `tool/name`, `agent/system`, `prompt/messages`, `message/role`, etc. (legacy names still work)
- **Provider introspection** — `llm/set-default`, `llm/list-providers`, `llm/current-provider`
- **Budget control** — `llm/set-budget`, `llm/clear-budget`, `llm/budget-remaining`
- **Gemini and Ollama tool-call support**
- **Auto rate-limit retry** — 3 attempts with exponential backoff
- **HTTP timeouts** — 120s on all provider requests
- **`conversation/say` options** — accepts optional `{:temperature :max-tokens :system}` map

### Fixed

- Website code examples now use valid, copy-pasteable Sema syntax

## 0.1.0

Initial release — Phases 1-8 complete.

- Scheme-like core with Clojure-style keywords, maps, vectors
- Trampoline-based tail-call optimization
- 226 stdlib builtins across 17 modules
- 29 LLM builtins: completion, chat, streaming, extraction, classification, tool use, agents
- 11 LLM providers: Anthropic, OpenAI, Gemini, Ollama, Groq, xAI, Mistral, Moonshot, Jina, Voyage, Cohere
- Module system with `import`/`export`
- Macros with quasiquote/unquote/splicing
- Error handling with `try`/`catch`/`throw` and stack traces
- REPL with readline, file runner, `-e`/`-p` eval modes
