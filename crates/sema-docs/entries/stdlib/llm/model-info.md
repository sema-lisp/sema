---
name: "llm/model-info"
module: "llm"
params: [{ name: provider-or-model, type: "keyword | string" }, { name: model, type: string, optional: true }]
returns: "map | nil"
see_also: ["llm/pricing-status", "llm/set-pricing"]
syntax: "(llm/model-info model) or (llm/model-info provider model)"
---

Return pricing and token window limits for a model from the embedded models.dev catalog, or `nil` when the model is unknown.

Pass `(llm/model-info model)` for the canonical first-party listing, or `(llm/model-info :provider model)` for provider-specific pricing and limits.

Returned keys (absent when not published by the catalog):

- `:input-cost` — USD per 1M input tokens
- `:output-cost` — USD per 1M output tokens
- `:cache-read-cost` — USD per 1M cached-input read tokens
- `:cache-write-cost` — USD per 1M cache-write tokens
- `:context-window` — total context window in tokens
- `:input-limit` — input token limit when distinct from `:context-window`
- `:output-limit` — maximum output tokens per response

```sema
(llm/model-info "claude-sonnet-4-6")
; => {:cache-read-cost 0.3 :cache-write-cost 3.75 :context-window 1000000
;     :input-cost 3.0 :output-cost 15.0 :output-limit 128000}
```
