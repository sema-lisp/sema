---
name: "agent/run"
module: "agent"
params: [{ name: agent, type: agent }, { name: message, type: string }, { name: opts, type: map }]
returns: "string"
---

Run an agent on a user message, driving the full tool-execution loop up to the agent's `:max-turns`, and return the model's final reply.

The agent (built with `defagent`) carries a system prompt, a model, a tool set, and a turn cap. `agent/run` sends the message, lets the model call the agent's tools, feeds each tool result back, and repeats until the model answers without a tool call or `:max-turns` is hit. Tool-result correlation is handled for you — you never hand-wire the round-trip.

**Two shapes:**

- `(agent/run agent message)` — returns just the final reply **string**.
- `(agent/run agent message opts)` — returns a map `{:response ... :messages ... :session ... :usage ... :stop-reason ...}`, where `:messages` is the full conversation (so you can continue it), `:session` is a `Conversation` you can pass back in as `:session` on a later call, `:stop-reason` is the normalized keyword describing why the run stopped (`:end-turn`, `:max-tokens`, `:max-turns`, `:stop-sequence`, or `:content-filter`), and `:usage` is this turn's own token/cost tally — `{:prompt-tokens :completion-tokens :total-tokens :cache-read-tokens :cache-creation-tokens :model :cost-usd :calls}` (`:cost-usd` is present only when pricing for the model is known; `:calls` is the number of billed provider round trips this turn made). Unlike `llm/last-usage` (most recent call only) or `llm/session-usage` (every call in the process, needs diffing to attribute one turn), `:usage` is exactly this turn's total, correctly summed across every round of the tool loop. `opts` accepts per-run overrides (`:model`, `:max-tokens`, `:temperature`, `:reasoning-effort`, `:timeout`, `:max-turns`, `:on-max-tokens`), `:messages` (prior history to resume from), `:memory` (a `memory/open` handle: the thread's prior turns seed the conversation, and the run's new text turns are appended back — including the turns a cancelled run had produced), `:on-tool-call` (a callback fired for each tool call), `:authorize-tool-call` (a callback that decides whether each call runs), `:on-text` (a callback fired with each streamed assistant text delta), and `:on-partial` (a callback fired with the partial `{:response :messages :session :usage :stop-reason}` map when a cooperative run ends by error or cancellation — the only way to recover the transcript of a cancelled turn, since `async/await` on a cancelled task raises). The blocking path does not call `:on-partial`. The tool callback receives an event map: `{:event "start" :tool-call-id id :tool name :args …}` before the tool runs and `{:event "end" :tool-call-id id :tool name :args … :result … :error bool :duration-ms n}` after. `:tool-call-id` is the provider's call id, so two calls with the same name and arguments stay distinct.

`:authorize-tool-call` is called once per tool call with `{:tool-call-id id :tool name :args …}`, after the arguments pass the tool's schema and before the handler runs. `:args` holds the arguments the handler receives, including declared `:default` values. Only the keyword `:allow` runs the handler. Any other return value, and any error raised by the callback, makes the call fail with a tool result that says the call was not authorized; the callback's error text is not sent to the model. The run continues with the remaining calls, and these failures count toward the limit of 5 consecutive tool errors. The callback does not replace policy: a call blocked by the active policy never reaches it. In a cooperative run the callback may suspend (for example on `channel/recv` while a user answers); cancelling the run while it waits leaves the handler uncalled. A value that is not a function raises an error before the first provider round. `:on-tool-call` stays an observer: its return value is ignored. `:on-text` is called with each text chunk as the reply is generated, so a front-end can render the answer live; the streamed chunks concatenate to `:response`. Without `:on-text` the reply is returned whole (non-streaming). Tool calls work under streaming too. `:on-partial` runs in the cancelled task's last step, which cannot park again: it must only capture the value (`set!`), never suspend on I/O or `async/await`. If it raises, its error is ignored so it cannot replace the run's original error. It reports the rounds that completed; the text of a round still streaming when the cancel lands is delivered through `:on-text` only.

When `:max-tokens` is unset on both the agent and `opts`, providers that make the field optional (OpenAI, Gemini, Ollama, OpenAI-compatible) omit it so the model uses its own output limit. Anthropic requires the field on the wire, so unset calls default to 16,384 non-streaming (up to 64,000 when streaming), and requests above 16,384 stream internally over SSE.

If a response hits `max_tokens` during a tool call, the agent loop does not execute the truncated tool call. It feeds back a correlated tool error telling the model to split the output into smaller chunks. For truncated plain-text replies, `:on-max-tokens` controls the behavior: `:return` (default) returns the partial text with `:stop-reason :max-tokens`, `:continue` prompts the model to continue up to 3 times and joins the text, and `:error` raises an LLM error. A turn that hits `:max-turns` returns the last content with `:stop-reason :max-turns`.

**Long-context management and prompt caching.** Tool outputs are bounded inline on entry to history (default 50 KiB / 2,000 lines, keeping head and tail with an omitted-size marker; override with `:max-tool-result-bytes` and `:max-tool-result-lines`, or set either to `nil` for unlimited). When conversation tokens approach the model's context window (tracked via provider-reported usage plus a conservative trailing-delta estimate), or when a provider returns a context-overflow error, `agent/run` automatically summarizes older turns into a structured checkpoint while keeping recent turns intact and preserving tool-call correlation. Proactive compaction reuses the live prompt prefix first and falls back to flat-text progressive shrinking on overflow. Reactive overflow recovery compacts and retries up to 2 times. Configure with `:compaction` (`:auto` default, or `#f`/`:none` to disable), `:context-window`, `:compact-at`, `:keep-recent-tokens` (default 20,000), `:num-ctx` (Ollama KV-cache window), `:keep-alive` (Ollama model retention, e.g. `"30m"` or `0`), `:prompt-cache` (defaults to enabled on `agent/run`; accepts `#f`/`:none`, `#t`/`:auto`, or `{:ttl "1h"}`), and `:on-compact` (observer callback receiving `{:reason :messages-before :messages-after :tokens-before :tokens-after :strategy :summary}`). The 3-arg result map includes `:compactions` with the number of compactions performed.

```sema
(defagent weather-bot
  {:system "You report the weather concisely."
   :model "claude-haiku-4-5-20251001"
   :tools [get-weather]
   :max-turns 5})

;; simple: just the final answer
(agent/run weather-bot "What's the weather in Oslo?")
; => "Oslo is 4°C and cloudy."

;; resumable: keep the full transcript and log each tool call
(define out
  (agent/run weather-bot "And tomorrow?"
    {:messages prior-history
     :on-tool-call (fn (ev) (println (:event ev) " " (:tool ev)))
     ;; ask before every call; only :allow runs the tool
     :authorize-tool-call (fn (call) (if (= (:tool call) "get-weather") :allow :deny))}))
(:response out)   ; the reply string
(:messages out)   ; the conversation, ready to pass back in as :messages
```

See also: `defagent`, `deftool`, `agent/tools`, `agent/max-turns`, `agent/max-tokens`, `memory/open`.
