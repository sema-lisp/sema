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
- `(agent/run agent message opts)` — returns a map `{:response ... :messages ... :session ... :usage ...}`, where `:messages` is the full conversation (so you can continue it), `:session` is a `Conversation` you can pass back in as `:session` on a later call, and `:usage` is this turn's own token/cost tally — `{:prompt-tokens :completion-tokens :total-tokens :cache-read-tokens :cache-creation-tokens :model :cost-usd :calls}` (`:cost-usd` is present only when pricing for the model is known; `:calls` is the number of billed provider round trips this turn made). Unlike `llm/last-usage` (most recent call only) or `llm/session-usage` (every call in the process, needs diffing to attribute one turn), `:usage` is exactly this turn's total, correctly summed across every round of the tool loop. `opts` accepts `:messages` (prior history to resume from), `:memory` (a `memory/open` handle: the thread's prior turns seed the conversation, and the run's new text turns are appended back — including the turns a cancelled run had produced), `:on-tool-call` (a callback fired for each tool call), `:authorize-tool-call` (a callback that decides whether each call runs), `:on-text` (a callback fired with each streamed assistant text delta), and `:on-partial` (a callback fired with the partial `{:response :messages :session :usage}` map when a cooperative run ends by error or cancellation — the only way to recover the transcript of a cancelled turn, since `async/await` on a cancelled task raises). The blocking path does not call `:on-partial`. The tool callback receives an event map: `{:event "start" :tool-call-id id :tool name :args …}` before the tool runs and `{:event "end" :tool-call-id id :tool name :args … :result … :error bool :duration-ms n}` after. `:tool-call-id` is the provider's call id, so two calls with the same name and arguments stay distinct.

`:authorize-tool-call` is called once per tool call with `{:tool-call-id id :tool name :args …}`, after the arguments pass the tool's schema and before the handler runs. `:args` holds the arguments the handler receives, including declared `:default` values. Only the keyword `:allow` runs the handler. Any other return value, and any error raised by the callback, makes the call fail with a tool result that says the call was not authorized; the callback's error text is not sent to the model. The run continues with the remaining calls, and these failures count toward the limit of 5 consecutive tool errors. The callback does not replace policy: a call blocked by the active policy never reaches it. In a cooperative run the callback may suspend (for example on `channel/recv` while a user answers); cancelling the run while it waits leaves the handler uncalled. A value that is not a function raises an error before the first provider round. `:on-tool-call` stays an observer: its return value is ignored. `:on-text` is called with each text chunk as the reply is generated, so a front-end can render the answer live; the streamed chunks concatenate to `:response`. Without `:on-text` the reply is returned whole (non-streaming). Tool calls work under streaming too. `:on-partial` runs in the cancelled task's last step, which cannot park again: it must only capture the value (`set!`), never suspend on I/O or `async/await`. If it raises, its error is ignored so it cannot replace the run's original error. It reports the rounds that completed; the text of a round still streaming when the cancel lands is delivered through `:on-text` only.

Each turn is generated with a fixed `max-tokens` of 4096. A turn that hits `:max-turns` returns whatever the model last produced — it does not error, so check the reply if the task may not have completed.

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

See also: `defagent`, `deftool`, `agent/tools`, `agent/max-turns`, `memory/open`.
