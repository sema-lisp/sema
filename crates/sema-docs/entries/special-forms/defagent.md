---
name: "defagent"
module: "special-forms"
syntax: "(defagent name {:system \"...\" :tools [...] :model \"...\" :max-turns N :max-tokens N})"
---

Define an LLM agent. The `name` must be a symbol. The second argument is an options map that configures the agent:

- `:system` — system prompt string
- `:tools` — vector or list of tool values created with `deftool`
- `:model` — model id string (omit to use the default provider model)
- `:max-turns` — maximum number of tool-execution rounds (default `10`)
- `:max-tokens` — optional positive integer output token cap per turn (default unset)
- `:temperature` — optional sampling temperature number
- `:reasoning-effort` — optional reasoning tier (`:none`, `:minimal`, `:low`, `:medium`, `:high`, `:xhigh`)
- `:timeout` — optional per-request timeout in milliseconds
- `:on-max-tokens` — behavior when a plain-text reply hits `max_tokens`: `:return` (default), `:continue`, or `:error`
- `:max-tool-result-bytes` — inline tool-result byte cap (default `51200`; `nil` for unlimited)
- `:max-tool-result-lines` — inline tool-result line cap (default `2000`; `nil` for unlimited)
- `:compaction` — automatic long-context compaction: `#t`/`:auto` (default) or `#f`/`:none`
- `:context-window` — explicit context window override in tokens
- `:compact-at` — explicit proactive compaction threshold in tokens
- `:keep-recent-tokens` — recent history token budget preserved verbatim across compaction (default `20000`)
- `:num-ctx` — Ollama KV-cache context size (`options.num_ctx`)
- `:keep-alive` — Ollama model retention duration string (e.g. `"30m"`) or integer seconds
- `:prompt-cache` — provider prompt-caching policy: `#t`/`:auto` (default on `agent/run`), `#f`/`:none`, or `{:ttl "1h"}`

The agent value is bound to `name` in the current environment and is also returned by the form. You can inspect an agent with accessor functions: `agent/name`, `agent/system`, `agent/tools`, `agent/model`, `agent/max-turns`, and `agent/max-tokens`. Use `agent?` to check if a value is an agent.

```sema
(defagent greeter
  {:system "You are a friendly greeter. Keep responses brief."
   :model "claude-sonnet"
   :max-turns 5})
```

Defining an agent with tools:

```sema
(deftool get-weather
  "Get the current weather for a location."
  {:location {:type :string :description "City name"}}
  (lambda (location)
    (format "Sunny and 22°C in ~a" location)))

(defagent weather-bot
  {:system "You are a weather assistant."
   :tools [get-weather]
   :max-turns 10})
```

Inspecting an agent:

```sema
(agent/name greeter)       ; => "greeter"
(agent/system greeter)     ; => "You are a friendly greeter..."
(agent/max-turns greeter)  ; => 5
(agent? greeter)           ; => #t
```
