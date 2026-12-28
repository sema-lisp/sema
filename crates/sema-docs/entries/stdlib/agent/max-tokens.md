---
name: "agent/max-tokens"
module: "agent"
params: [{ name: agent, type: agent }]
returns: "int | nil"
---

Return the output token cap configured on an agent, or `nil` when unset (letting the provider use its model limit).

```sema
(defagent coder {:model "claude-sonnet-4-6" :max-tokens 16384})
(agent/max-tokens coder)   ; => 16384

(defagent default-bot {:model "claude-sonnet-4-6"})
(agent/max-tokens default-bot)   ; => nil
```

See also: `defagent`, `agent/max-turns`, `agent/run`.
