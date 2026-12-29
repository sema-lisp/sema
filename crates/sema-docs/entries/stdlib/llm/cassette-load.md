---
name: "llm/cassette-load"
module: "llm"
params: [{ name: path, type: string }, { name: opts, type: map }]
returns: "nil"
see_also: ["llm/cassette-save", "llm/cassette-eject", "llm/with-cassette"]
---

Install a cassette for subsequent calls in the current evaluation and, when called at top level of a root evaluation, persist it for later REPL turns and notebook cells. Calls inside `llm/with-cassette` or a spawned task stay scoped to that block or task. Tasks spawned after the load inherit the cassette; tasks already spawned keep the cassette they captured. The opts map is optional and accepts `:mode` (`:auto` default, `:record`, or `:replay`). Use `llm/cassette-save` to flush and `llm/cassette-eject` to remove it. For scoped use prefer `llm/with-cassette`.

```sema
(llm/cassette-load "tapes/suite.jsonl" {:mode :replay})
```
