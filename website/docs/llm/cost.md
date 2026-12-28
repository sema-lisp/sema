---
description: "LLM cost tracking and budget caps in Sema: token usage and cost per call or session, dollar or token limits with llm/with-budget, and custom pricing."
outline: [2, 3]
---

# Cost Tracking & Budgets

## Usage Tracking

### `llm/last-usage`

Get token usage from the most recent LLM call.

```sema
(llm/last-usage)
; => {:prompt-tokens 42 :completion-tokens 15 :total-tokens 57
;     :cache-read-tokens 0 :cache-creation-tokens 0
;     :model "..." :cost-usd 0.0003}
```

### `llm/session-usage`

Get cumulative usage across all LLM calls in the current session.

```sema
(llm/session-usage)
; => {:prompt-tokens 1280 :completion-tokens 410 :total-tokens 1690
;     :cache-read-tokens 1024 :cache-creation-tokens 0 :cost-usd 0.012}
```

### Per-turn attribution: `agent/run`'s `:usage`

`llm/last-usage` covers one call and `llm/session-usage` covers every call in
the process — neither attributes a single agent turn that makes N provider
calls in its tool loop. The map `agent/run` returns carries `:usage`: exactly
that turn's total, in the same shape as `llm/session-usage` plus `:model` and
`:calls` (the number of billed round trips). See
[Tools & Agents](./tools-agents#agent-run).

```sema
(let ((result (agent/run weather-bot "Weather in Tokyo?" {})))
  (:cost-usd (:usage result)))   ; => this turn's cost, not the session's
```

### Notebook cost tracking

The [notebook](../notebook#llm-cost-tracking) applies the same attribution per
cell: each cell's output records its cost and token counts (shown as a badge),
and the status bar shows the session total, matching `(llm/session-usage)`.

#### Prompt-cache tokens

`:cache-read-tokens` and `:cache-creation-tokens` report how many input tokens
were served from (or written to) the provider's **prompt cache** — large savings
when you repeat a stable prefix across calls.

- **OpenAI**, **Gemini** (2.5+), **Groq**, **xAI**, **Mistral**, **Moonshot**,
  and **DeepSeek** report `:cache-read-tokens` as a subset of `:prompt-tokens`.
- **Anthropic** reports `:cache-read-tokens` and `:cache-creation-tokens`
  *separately* from `:prompt-tokens` (attached via `cache_control` breakpoints
  when `:prompt-cache` is enabled; see [Provider Prompt Caching](./caching#provider-prompt-caching)).
- Providers that don't report cache counts leave these at `0`.

`:cost-usd` and `llm/with-budget` price cache reads and writes using the model's
`:cache-read-cost` and `:cache-write-cost` rates from the bundled catalog (when
available), subtracting cached reads from `:prompt-tokens` on providers that
report inclusive totals and adding them on Anthropic.

### `llm/reset-usage`

Reset session usage counters.

```sema
(llm/reset-usage)
```

## Pricing Sources

Sema tracks LLM costs using pricing data from these sources, checked in this order:

1. **Custom pricing** — set via `(llm/set-pricing "model" input output)`, always wins
2. **Bundled price list** — a [models.dev](https://models.dev) snapshot (2,400+ models) that ships with Sema, so cost tracking works fully offline with no network calls
3. **Unknown** — if no source matches, cost tracking returns `nil` and budget enforcement is best-effort

The embedded snapshot is refreshed by maintainers with `jake update-pricing` and shipped in patch releases. Prices are matched by model id, preferring the canonical first-party listing; when the serving provider is known (e.g. inside an `llm/with-fallback` chain), a reseller/gateway that lists the same model at a different rate is priced correctly.

### `llm/pricing-status`

Check the pricing source and the snapshot date.

```sema
(llm/pricing-status)
; => {:source "embedded" :updated-at "2026-06-18"}
```

### `llm/model-info`

Inspect pricing and token window limits for a model from the bundled
[models.dev](https://models.dev) catalog, or `nil` when the model is unknown.
Pass a model id for the canonical first-party entry, or a provider keyword and
model id for provider-specific rates and limits.

```sema
(llm/model-info "claude-sonnet-4-6")
; => {:cache-read-cost 0.3 :cache-write-cost 3.75 :context-window 1000000
;     :input-cost 3.0 :output-cost 15.0 :output-limit 128000}

(llm/model-info :openrouter "anthropic/claude-sonnet-4-6")
```

Returned keys (omitted when not published for a model): `:input-cost`,
`:output-cost`, `:cache-read-cost`, `:cache-write-cost` (USD per 1M tokens),
`:context-window`, `:input-limit`, and `:output-limit` (tokens).

## Budget Enforcement

> **Note:** If pricing is unknown for a model (not in any source), budget enforcement operates in best-effort mode — the call proceeds with a one-time warning. Use `(llm/set-pricing)` to set pricing for unlisted models.

### `llm/set-budget`

Set a spending limit (in dollars) for the session. LLM calls that would exceed the budget will fail.

```sema
(llm/set-budget 1.00)   ; set $1.00 spending limit
```

### `llm/budget-remaining`

Check current budget status.

```sema
(llm/budget-remaining)   ; => {:limit 1.0 :spent 0.05 :remaining 0.95}
```

### `llm/with-budget`

Scoped budget — sets spending limits for the duration of a thunk, then restores the previous budget when done. At least one of `:max-cost-usd` or `:max-tokens` is required. When both are provided, **whichever limit is hit first** triggers the error.

```sema
;; Cost-based budget
(llm/with-budget {:max-cost-usd 0.50} (lambda ()
  (llm/complete "Expensive operation")))

;; Token-based budget (useful when pricing is unknown or stale)
(llm/with-budget {:max-tokens 10000} (lambda ()
  (llm/complete "Limited tokens")))

;; Both limits — whichever is reached first stops execution
(llm/with-budget {:max-cost-usd 1.00 :max-tokens 50000} (lambda ()
  (llm/complete "Double-capped")
  (println (format "Budget: ~a" (llm/budget-remaining)))))
```

When a token budget is active, `llm/budget-remaining` includes `:token-limit`, `:tokens-spent`, and `:tokens-remaining` in addition to the cost fields.

#### Streaming and the budget

By default, budgets enforce on **non-streaming** calls (the spend is known after each call completes). A stream's cost isn't known until it ends, so streams aren't budget-gated unless you opt in with `:on-stream :pre-gate` — which refuses to **open** a stream once the scope's spend is already at the cap:

```sema
(llm/with-budget {:max-cost-usd 0.50 :on-stream :pre-gate} (lambda ()
  (llm/stream "..." on-token)))   ; blocked at open once $0.50 is spent
```

A single in-flight stream can still push *past* the cap (you only learn its cost when it finishes), but the next call is blocked. Usage is tracked either way.

### `llm/clear-budget`

Remove the spending limit.

```sema
(llm/clear-budget)
```

### `llm/set-pricing`

Set custom pricing for a model (overrides both dynamic and built-in pricing). Costs are per million tokens.

```sema
(llm/set-pricing "my-model" 1.0 3.0)   ; $1.00/M input, $3.00/M output
```

## Batch & Parallel

### `llm/batch`

Send multiple prompts concurrently and collect all results. When `:system` is
set in the optional options map, provider prompt caching is enabled by default
so batch items share the system-prompt prefix.

```sema
(llm/batch (list "Translate 'hello' to French"
                 "Translate 'hello' to Spanish"
                 "Translate 'hello' to German"))
```

### `llm/pmap`

Map a function over items, sending all resulting prompts in parallel. When
`:system` is set, provider prompt caching is enabled by default.

```sema
(llm/pmap
  (fn (word) (format "Define: ~a" word))
  '("serendipity" "ephemeral" "ubiquitous")
  {:max-tokens 50})
```
