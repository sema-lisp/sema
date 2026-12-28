---
name: "llm/session-usage"
module: "llm"
params: []
returns: "map"
see_also: ["llm/last-usage", "llm/reset-usage", "llm/budget-remaining"]
syntax: "(llm/session-usage)"
---

Return cumulative token usage for the whole session as a map with `:prompt-tokens`, `:completion-tokens`, `:total-tokens`, `:cache-read-tokens`, `:cache-creation-tokens`, and cache-aware `:cost-usd`. The totals accumulate across all LLM calls until reset with `llm/reset-usage`.

```sema
(llm/session-usage)   ; => {:prompt-tokens 120 :completion-tokens 340 :total-tokens 460 :cost-usd 0.0021}
```
