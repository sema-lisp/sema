---
name: "llm/last-usage"
module: "llm"
params: []
returns: "map or nil"
see_also: ["llm/session-usage", "llm/reset-usage", "llm/set-pricing"]
syntax: "(llm/last-usage)"
---

Return token usage for the most recent LLM call as a map with `:prompt-tokens`, `:completion-tokens`, `:total-tokens`, `:cache-read-tokens`, `:cache-creation-tokens`, `:model`, and (when pricing is known) cache-aware `:cost-usd`. Returns nil if no call has been made yet.

```sema
(llm/complete "hi")
(llm/last-usage)   ; => {:prompt-tokens 8 :completion-tokens 12 :total-tokens 20 :model "..."}
```
