---
description: Define LLM tools with deftool and agents with defagent in Sema, then run the tool-calling loop with agent/run, with message history, memory and callbacks.
outline: [2, 3]
---

# Tools & Agents

## Tools

Tools let you define functions that the LLM can invoke during a conversation. The LLM sees the tool's name, description, and parameter schema, and can call it when appropriate.

### `deftool`

Define a tool with a name, description, parameter schema, and handler function.

```sema
(deftool lookup-capital
  "Look up the capital of a country"
  {:country {:type :string :description "Country name"}}
  (lambda (country)
    (cond
      ((= country "Norway") "Oslo")
      ((= country "France") "Paris")
      (else "Unknown"))))
```

An optional options map goes between the parameter schema and the handler. It
accepts one key, `:policy-subjects`, which declares the file, network, command,
or external action the tool performs. A workflow policy `:subjects` rule matches
those declarations — see
[Semantic subjects](/docs/llm/workflows#semantic-subjects).

```sema
(deftool read-source
  "Read a source file."
  {:path {:type :string}}
  {:policy-subjects [{:kind :file-read :path-arg :path}]}
  (lambda (path) (file/read path)))
```

### Using Tools with Chat

Pass tools to `llm/chat` — the LLM will call them automatically when needed.

```sema
(llm/chat
  (list (message :user "What is the capital of Norway?"))
  {:tools (list lookup-capital) :max-tokens 100})
```

### Inspecting Tools

### `tool/name`

```sema
(tool/name lookup-capital)              ; => "lookup-capital"
```

### `tool/description`

```sema
(tool/description lookup-capital)       ; => "Look up the capital..."
```

### `tool/parameters`

```sema
(tool/parameters lookup-capital)        ; => {:country {:type :string ...}}
```

### `tool/policy-subjects`

```sema
(tool/policy-subjects read-source)      ; => [{:kind :file-read :path-arg :path}]
(tool/policy-subjects lookup-capital)   ; => []
```

### `tool?`

```sema
(tool? lookup-capital)                  ; => #t
```

## Agents

Agents combine a system prompt, tools, and a multi-turn loop. They handle the back-and-forth of tool calls automatically.

### `defagent`

Define an agent with a system prompt, tools, model, and turn limit.

```sema
(deftool get-weather
  "Get weather for a city"
  {:city {:type :string}}
  (lambda (city)
    (format "~a: 22°C, sunny" city)))

(defagent weather-bot
  {:system "You are a weather assistant. Use the get-weather tool."
   :tools [get-weather]
   :model "claude-haiku-4-5-20251001"
   :max-turns 3
   :max-tokens 16384               ; optional output cap per turn (omit for provider default)
   :temperature 0.2                ; optional sampling temperature
   :reasoning-effort :low          ; optional reasoning tier
   :timeout 60000                  ; optional per-request timeout (ms)
   :on-max-tokens :return          ; :return (default), :continue, or :error
   :max-tool-result-bytes 51200    ; per-result cap in bytes (default 50 KiB; nil = unlimited)
   :max-tool-result-lines 2000     ; per-result cap in lines (default 2000; nil = unlimited)
   :compaction :auto               ; :auto/#t (default) or :none/#f
   :context-window nil             ; explicit input window override (tokens)
   :compact-at nil                 ; explicit compaction threshold (tokens)
   :keep-recent-tokens 20000       ; recent history budget kept verbatim on compaction
   :num-ctx nil                    ; Ollama options.num_ctx override
   :keep-alive nil                 ; Ollama keep_alive (e.g. "30m" or 0)
   :prompt-cache :auto})           ; :auto/#t (default), :none/#f, or {:ttl "1h"}
```

### `agent/run`

Run an agent with a user message. The agent loops, calling tools as needed, until it has a final answer or hits the turn limit. The two-argument form returns the final answer as a **string**:

```sema
(agent/run weather-bot "What's the weather in Tokyo?")  ; => "It's sunny, 22°C."
```

An optional third argument takes per-run options. **Passing an options map changes the return value** to a map with the final reply *and* the full message history:

```sema
(define result
  (agent/run weather-bot "What's the weather in Tokyo?"
    {:max-tokens 32768             ; per-run overrides (precedence: run opts > agent > default)
     :reasoning-effort :high       ; reasoning effort for this run (see Completion)
     :on-max-tokens :return        ; :return (default), :continue, or :error
     :compaction :auto             ; :auto/#t (default) or :none/#f
     :max-tool-result-bytes 51200  ; per-tool-result byte cap (nil = unlimited)
     :max-tool-result-lines 2000   ; per-tool-result line cap (nil = unlimited)
     :context-window nil           ; explicit input window override (tokens)
     :compact-at nil               ; explicit compaction threshold (tokens)
     :keep-recent-tokens 20000     ; recent tokens kept verbatim during compaction
     :num-ctx nil                  ; Ollama options.num_ctx override
     :keep-alive nil               ; Ollama keep_alive override
     :prompt-cache :auto           ; :auto/#t (default), :none/#f, or {:ttl "1h"}
     :on-compact observe-compact   ; observe each compaction event — see below
     :messages prior-history       ; seed the loop with prior conversation
     :memory mem                   ; persistent thread — see Agent Memory
     :on-tool-call observe-tool     ; observe each tool call — see below
     :authorize-tool-call approve   ; decide whether each tool call runs — see below
     :on-partial keep-partial}))    ; keep the transcript if the run is cancelled

(:response result)     ; => the final answer string
(:stop-reason result)  ; => :end-turn, :max-tokens, :max-turns, etc.
(:compactions result)  ; => number of history compactions run in this call
(:messages result)     ; => the full conversation (to continue or inspect)
(:usage result)        ; => this turn's own token/cost tally, summed across
                       ;    every round of the tool loop — see Cost Tracking
```

`:usage` is `{:prompt-tokens :completion-tokens :total-tokens
:cache-read-tokens :cache-creation-tokens :model :cost-usd :calls}` —
`:cost-usd` only when the model is priced, `:calls` the number of billed
provider round trips. Unlike `llm/last-usage` (most recent call only) or
`llm/session-usage` (every call in the process), it is exactly this turn's
total.

**Observing tool calls.** `:on-tool-call` fires once when each tool starts and once when it ends. The event is a map — branch on `(:event e)`, the string `"start"` or `"end"`:

```sema
(define (observe-tool e)
  (when (= (:event e) "end")
    (println (:tool e) "→" (:result e) (format "(~ams)" (:duration-ms e)))))
```

The event map carries `:event` (`"start"` / `"end"`), `:tool-call-id` (the provider's id for the call), `:tool` (the tool name), and `:args`; on `"end"` it adds `:result` (a preview of the return value), `:error` (a boolean), and `:duration-ms`. `:on-tool-call` only observes: its return value and errors are ignored.

**Authorizing tool calls.** `:authorize-tool-call` lets the application decide, per call, whether a tool runs. Sema calls it once for each tool call, after the arguments pass the tool's schema and before the handler runs:

```sema
(define (approve call)
  ;; call => {:tool-call-id "call_1" :tool "write-file" :args {:path "a.txt" :mode "w"}}
  (if (= (:tool call) "read-file") :allow :deny))

(agent/run coder "Tidy the notes" {:authorize-tool-call approve})
```

- `:args` holds the arguments the handler receives, including declared `:default` values.
- Only the keyword `:allow` runs the handler. `:deny`, any other value, and an error raised by the callback all fail the call. The model sees the tool result `tool call to 'write-file' was not authorized`; the callback's own error text stays out of the history.
- A failed authorization does not stop the run: the remaining calls in the same batch are decided one by one. It counts as a tool error, so 5 in a row abort the run.
- Calls with invalid arguments fail before the callback is asked. Calls blocked by the active policy never reach it.
- In a cooperative run (inside `async/spawn`, or any runtime task) the callback may wait, for example on `(channel/recv answers)` while a user decides. Cancelling the run while it waits cancels the turn and the handler never runs; a later answer has no effect. Outside a runtime task the callback runs inline and cannot wait.
- Tools from `mcp/tools->sema` go through the same check, so a refused call sends no request to the MCP server.

The application keeps the policy choices: which calls to ask about, whether to remember an answer, and whether files changed while the user was deciding.

**Keeping the transcript of a cancelled run.** A run stopped with `async/cancel`
has no return value — `async/await` raises instead — so the conversation it had
assembled would be lost. `:on-partial` receives that conversation as the usual
`{:response :messages :session :usage}` map, just before the cancellation propagates:

```sema
(define partial nil)
(define (keep-partial r) (set! partial r))

(let ((p (async/spawn (fn () (agent/run weather-bot "..." {:on-partial keep-partial})))))
  (async/spawn (fn () (async/sleep 250) (async/cancel p)))
  (try (async/await p) (catch e nil)))

(:messages partial)   ; the rounds that completed, ready to pass back as :messages
```

The callback also fires when a run ends with an error. It runs in the cancelled
task's last step, which cannot park again, so it must only capture the value —
never `async/await` or start I/O. It reports the rounds that completed; the text
of a round still streaming when the cancel lands arrives through `:on-text`
only. To persist the turns instead of holding them in memory, use `:memory` — a
cancelled run writes its turns back to the thread too (see Agent Memory).

**Output limits and truncation recovery.** When `:max-tokens` is omitted, Sema does not cap replies to 4096 tokens: providers that allow an unset limit use their model default, while Anthropic uses the model's catalog output limit (capped at `16384` for non-streaming calls, and switching automatically to internal SSE streaming above `16384`). If a tool call is cut off mid-JSON by `max_tokens`, the loop returns an error tool result asking the model to split or shorten the call instead of executing partial arguments. For plain-text replies that stop with `max_tokens`, `:on-max-tokens` controls the behavior: `:return` (default) returns the partial text with `:stop-reason :max-tokens`, `:continue` requests up to 3 automatic continuations and stitches them together, and `:error` raises an error.

**Long contexts and automatic compaction.** Large tool outputs are truncated at entry before entering history (default `51200` bytes and `2000` lines, keeping head and tail with a truncation notice; pass `nil` to `:max-tool-result-bytes` or `:max-tool-result-lines` to disable a limit).

When `:compaction` is enabled (the default), the loop tracks input context usage using the provider's last measured prompt tokens plus an estimate for messages added since that call. Before the estimated input exceeds the compaction threshold (or if the provider returns a context-overflow error or silent overflow), the loop summarizes older messages into a structured checkpoint while keeping recent turns intact and never splitting a tool call from its tool results. It tries the live conversation prefix first, then falls back to progressive transcript shrinking if the compaction request itself overflows. Reactive overflow recovery retries up to 2 times before returning an error.

Pass `:on-compact` to observe each compaction event. The callback receives a map with `:reason` (`:proactive` or `:overflow`), `:messages-before`, `:messages-after`, `:tokens-before`, `:tokens-after`, `:strategy` (`:live-prefix` or `:flat-text`), and `:summary`. Its return value and errors are ignored.

**Provider prompt caching.** Multi-turn `agent/run` loops enable provider prompt caching by default (Anthropic `cache_control` breakpoints on the last tool, system prompt, and rolling message tail; `prompt_cache_key` on official OpenAI, Mistral, and Moonshot; `x-grok-conv-id` on xAI). Live-prefix compaction reuses the warm cache, while flat-text fallback disables cache writes for its one-off summary. Override per agent or per run with `:prompt-cache #f` (`:none`) or `:prompt-cache {:ttl "1h"}`. See [Caching](./caching#provider-prompt-caching) for full details.

**Error recovery.** A tool that throws, isn't found, or is called with arguments
that don't match its declared schema does **not** abort the run — the error is
fed back to the model as the tool result so it can correct itself and continue.
The loop is bounded by `:max-turns` and aborts after 5 consecutive tool errors.

### Inspecting Agents

### `agent/name`

```sema
(agent/name weather-bot)                ; => "weather-bot"
```

### `agent/system`

```sema
(agent/system weather-bot)              ; => "You are a weather assistant..."
```

### `agent/tools`

```sema
(agent/tools weather-bot)               ; => list of tool values
```

### `agent/model`

```sema
(agent/model weather-bot)               ; => "claude-haiku-4-5-20251001"
```

### `agent/max-turns`

```sema
(agent/max-turns weather-bot)           ; => 3
```

### `agent/max-tokens`

```sema
(agent/max-tokens weather-bot)          ; => 16384 (or nil if unset)
```

### `agent?`

```sema
(agent? weather-bot)                    ; => #t
```
