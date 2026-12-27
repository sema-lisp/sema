//! MCP cassette hook — a crate-neutral callback so `sema-mcp` can record/replay
//! connect handshakes, tool listings, and tool calls through the LLM cassette
//! that lives in `sema-llm`, without a dependency edge between the two crates.
//!
//! `sema-llm` owns the tape and installs the hook at interpreter init (a function
//! pointer into its task-scoped cassette selection, like other callback hooks);
//! `sema-mcp` consults the hook around `mcp/connect`, `mcp/tools`/`mcp/tools->sema`,
//! and `mcp/call`. When no cassette is selected the hook returns no decision and
//! operations pass straight through.

use std::cell::RefCell;
use std::rc::Rc;

use serde_json::Value;

/// Which MCP client interaction a cassette entry represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpCassetteKind {
    /// `mcp/connect` (`initialize` + `notifications/initialized`).
    Connect,
    /// `mcp/tools` / `mcp/tools->sema` (`tools/list`).
    Tools,
    /// `mcp/call` (`tools/call`).
    Call,
}

impl McpCassetteKind {
    /// Wire `kind` string written to and matched in the NDJSON tape.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "mcp-connect",
            Self::Tools => "mcp-tools",
            Self::Call => "mcp-call",
        }
    }
}

/// A cassette selected at dispatch time. The capability retains the exact tape
/// independently of ambient task scope, so an asynchronous completion records
/// into the cassette that authorized the call.
pub struct McpCassetteRecorder {
    target: Rc<dyn McpCassetteRecordTarget>,
    kind: McpCassetteKind,
    key: String,
}

impl McpCassetteRecorder {
    pub fn new(
        target: Rc<dyn McpCassetteRecordTarget>,
        kind: McpCassetteKind,
        key: String,
    ) -> Self {
        Self { target, kind, key }
    }

    /// Consume the one-shot capability and record one successful interaction.
    pub fn record(self, value: &Value) {
        self.target.record(self.kind, &self.key, value);
    }
}

/// Host-owned cassette state behind [`McpCassetteRecorder`]. Implementations
/// must not retain Sema `Value`/`Env` graph state; the runtime does not trace it.
pub trait McpCassetteRecordTarget {
    fn record(&self, kind: McpCassetteKind, key: &str, value: &Value);
}

/// What to do for an MCP operation under an active cassette.
pub enum McpCassetteDecision {
    /// Serve this recorded result — do NOT touch the network or spawn a process.
    /// `strict` is `true` in `:replay` mode (no live fallback permitted) and
    /// `false` in `:auto` mode (a later unrecorded call may connect lazily).
    Replay { value: Value, strict: bool },
    /// Replay mode with no matching entry — a hard miss (surfaces drift).
    Miss,
    /// Perform the real operation, then record through this dispatch-time capability.
    Record(McpCassetteRecorder),
}

type DecideFn = fn(McpCassetteKind, &str) -> Option<McpCassetteDecision>;

thread_local! {
    static HOOK: RefCell<Option<DecideFn>> = const { RefCell::new(None) };
}

/// Register the cassette hook. Called by `sema-llm` during interpreter setup.
pub fn set_mcp_cassette_hook(decide: DecideFn) {
    HOOK.with(|h| *h.borrow_mut() = Some(decide));
}

/// Remove the cassette hook (operations pass straight through afterwards).
pub fn clear_mcp_cassette_hook() {
    HOOK.with(|h| *h.borrow_mut() = None);
}

/// Decide how to handle an MCP operation of `kind` for `key`; `None` when no
/// cassette is active.
pub fn mcp_cassette_decide(kind: McpCassetteKind, key: &str) -> Option<McpCassetteDecision> {
    HOOK.with(|h| h.borrow().as_ref().and_then(|decide| decide(kind, key)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    thread_local! {
        static TEST_TAPE: RefCell<HashMap<String, (McpCassetteKind, Value)>> =
            RefCell::new(HashMap::new());
    }

    struct TestRecorder;

    impl McpCassetteRecordTarget for TestRecorder {
        fn record(&self, kind: McpCassetteKind, key: &str, value: &Value) {
            TEST_TAPE.with(|t| {
                t.borrow_mut()
                    .insert(key.to_string(), (kind, value.clone()));
            });
        }
    }

    fn test_decide(kind: McpCassetteKind, key: &str) -> Option<McpCassetteDecision> {
        TEST_TAPE.with(|t| match t.borrow().get(key) {
            Some((stored_kind, v)) if *stored_kind == kind => Some(McpCassetteDecision::Replay {
                value: v.clone(),
                strict: true,
            }),
            Some(_) => Some(McpCassetteDecision::Miss),
            None => Some(McpCassetteDecision::Record(McpCassetteRecorder::new(
                Rc::new(TestRecorder),
                kind,
                key.to_string(),
            ))),
        })
    }

    #[test]
    fn hook_routes_decide_and_record() {
        // No hook → transparent.
        assert!(mcp_cassette_decide(McpCassetteKind::Call, "k").is_none());

        set_mcp_cassette_hook(test_decide);
        // Unknown key → Record.
        let recorder = match mcp_cassette_decide(McpCassetteKind::Call, "k") {
            Some(McpCassetteDecision::Record(recorder)) => recorder,
            _ => panic!("expected a record capability"),
        };
        // Record then replay the exact value.
        recorder.record(&serde_json::json!({"a": 1}));
        match mcp_cassette_decide(McpCassetteKind::Call, "k") {
            Some(McpCassetteDecision::Replay { value, strict }) => {
                assert_eq!(value, serde_json::json!({"a": 1}));
                assert!(strict);
            }
            _ => panic!("expected a replay hit"),
        }
        // Kind mismatch under same key → Miss.
        assert!(matches!(
            mcp_cassette_decide(McpCassetteKind::Connect, "k"),
            Some(McpCassetteDecision::Miss)
        ));

        clear_mcp_cassette_hook();
        assert!(mcp_cassette_decide(McpCassetteKind::Call, "k").is_none());
    }
}
