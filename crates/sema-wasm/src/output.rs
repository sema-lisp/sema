//! Root-tagged output pump for the Promise-driven eval seam (P6-3 step 2).
//!
//! `evalPromise` (`driver.rs`) submits its root with
//! `RootOptions { capture_output: true, .. }`, so its `println`/`print-err`
//! writes land in the interpreter's output sink (drained via
//! `Interpreter::take_output`) instead of process stdout/stderr — required so
//! two concurrent `evalPromise` roots' output stays attributable instead of
//! interleaving into one undifferentiated stream. This module drains that
//! sink once per drive turn and forwards each event to an optional JS
//! callback, tagged with the originating root id.
//!
//! The pre-existing `OUTPUT`/`LINE_BUF`/`OUTPUT_SINK` batching in `lib.rs`
//! (used by `eval`/`evalAsync`/`evalVM`/`runEntryAsync`/…) is untouched: those
//! entry points never opt into `capture_output`, so nothing they do reaches
//! this sink, and nothing here reaches theirs.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use js_sys::Function;
use sema_core::runtime::RootId;
use sema_eval::Interpreter;
use sema_vm::runtime::OutputEvent;
use wasm_bindgen::prelude::*;

/// One output event privately buffered for a Promise-driven debugger root.
/// The compatibility `output` array uses `text`; debugger clients that need
/// stream fidelity can consume both fields through `outputEvents`.
pub(crate) struct PromiseOutputEvent {
    pub(crate) stream: &'static str,
    pub(crate) text: String,
}

/// Join raw writes into one event per line, dropping the newline characters.
///
/// `println` writes its text and its newline separately, and `display` writes
/// fragments of a line. Debugger results list completed lines, so both are
/// joined here. Text on another stream starts a new line, and a final partial
/// line is kept.
pub(crate) fn events_by_line(events: Vec<PromiseOutputEvent>) -> Vec<PromiseOutputEvent> {
    let mut lines = Vec::new();
    let mut open: Option<PromiseOutputEvent> = None;
    for PromiseOutputEvent { stream, text } in events {
        for (i, part) in text.split('\n').enumerate() {
            if i > 0 {
                lines.push(open.take().unwrap_or(PromiseOutputEvent {
                    stream,
                    text: String::new(),
                }));
            }
            if part.is_empty() {
                continue;
            }
            if open.as_ref().is_some_and(|line| line.stream != stream) {
                lines.extend(open.take());
            }
            open.get_or_insert_with(|| PromiseOutputEvent {
                stream,
                text: String::new(),
            })
            .text
            .push_str(part);
        }
    }
    lines.extend(open);
    lines
}

/// Output collected by one compatibility wrapper while its Promise root is
/// pending. Captures are subscribers, rather than replacements for the public
/// Promise output sink, because several compatibility calls may overlap.
pub(crate) struct PromiseOutputCapture {
    root: Cell<Option<u64>>,
    partial: RefCell<String>,
    lines: RefCell<Vec<String>>,
}

impl PromiseOutputCapture {
    fn new() -> Self {
        Self {
            root: Cell::new(None),
            partial: RefCell::new(String::new()),
            lines: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn set_root(&self, root: u64) {
        self.root.set(Some(root));
    }

    pub(crate) fn take_lines(&self) -> Vec<String> {
        let tail = std::mem::take(&mut *self.partial.borrow_mut());
        if !tail.is_empty() {
            self.lines.borrow_mut().push(tail);
        }
        std::mem::take(&mut *self.lines.borrow_mut())
    }

    fn retain(&self, root: u64, text: String) {
        if self.root.get() != Some(root) {
            return;
        }
        let mut partial = self.partial.borrow_mut();
        let mut lines = self.lines.borrow_mut();
        let mut parts = text.split('\n');
        if let Some(first) = parts.next() {
            partial.push_str(first);
            for next in parts {
                lines.push(std::mem::take(&mut *partial));
                partial.push_str(next);
            }
        }
    }
}

/// One interpreter's root-tagged output sink. The callback is instance state:
/// two `SemaInterpreter` objects may use the same local root numbers without
/// replacing or receiving each other's output callbacks.
#[derive(Default)]
pub(crate) struct PromiseOutput {
    sink: RefCell<Option<Function>>,
    captures: RefCell<Vec<Weak<PromiseOutputCapture>>>,
}

impl PromiseOutput {
    /// Install (or clear, with `None`) the JS sink for root-tagged output.
    pub(crate) fn set_sink(&self, sink: Option<Function>) {
        *self.sink.borrow_mut() = sink;
    }

    /// Register an independent root-tagged capture. The caller keeps the
    /// returned handle alive until its Promise settles; stale weak entries are
    /// removed on the next output pump.
    pub(crate) fn capture(&self) -> Rc<PromiseOutputCapture> {
        let capture = Rc::new(PromiseOutputCapture::new());
        self.captures.borrow_mut().push(Rc::downgrade(&capture));
        capture
    }

    /// Drain every `OutputEvent` captured since the last call. Events belonging
    /// to `captured_root` are returned to that root's private debugger buffer;
    /// every other event is forwarded to the ordinary Promise sink in order.
    /// This keeps debugger action output out of an unrelated `evalPromise`
    /// callback without changing that callback's behavior for ordinary roots.
    pub(crate) fn pump(
        &self,
        interp: &Interpreter,
        captured_root: Option<RootId>,
        retain_captured: impl FnOnce(Vec<PromiseOutputEvent>),
    ) {
        let events = interp.take_output();
        if events.is_empty() {
            retain_captured(Vec::new());
            return;
        }
        let captures: Vec<Rc<PromiseOutputCapture>> = {
            let mut captures = self.captures.borrow_mut();
            captures.retain(|capture| capture.strong_count() > 0);
            captures.iter().filter_map(Weak::upgrade).collect()
        };
        let mut captured = Vec::new();
        let mut forwarded = Vec::new();
        for event in events {
            let (root, stream, text) = match event {
                OutputEvent::Stdout { root, text } => (root, "stdout", text),
                OutputEvent::Stderr { root, text } => (root, "stderr", text),
            };
            if captured_root == Some(root) {
                captured.push(PromiseOutputEvent { stream, text });
                continue;
            }
            for capture in &captures {
                capture.retain(root.get(), text.clone());
            }
            forwarded.push((root, stream, text));
        }

        // Retain private debugger output before invoking an ordinary sink: a
        // sink is arbitrary JS and may re-enter `debugStopPromise`, which must
        // still settle with every event produced before that stop.
        retain_captured(captured);
        let sink = self.sink.borrow().clone();
        for (root, stream, text) in forwarded {
            let Some(sink) = &sink else {
                continue;
            };
            let root_val = JsValue::from_f64(root_id_as_f64(root));
            let stream_val = JsValue::from_str(stream);
            let text_val = JsValue::from_str(&text);
            let _ = sink.call3(&JsValue::NULL, &root_val, &stream_val, &text_val);
        }
    }
}

/// `RootId`'s local (per-runtime) numeric component, wide enough for a JS
/// `number` correlation tag (well under `Number.MAX_SAFE_INTEGER`) — not a
/// stable wire format, just a same-session identity JS can compare/group by.
fn root_id_as_f64(root: RootId) -> f64 {
    root.get() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_keep_root_output_separate() {
        let a = PromiseOutputCapture::new();
        let b = PromiseOutputCapture::new();
        a.set_root(1);
        b.set_root(2);

        // The capture path compares only the local root component, matching the
        // same-session JavaScript ids returned by `evalPromise`.
        a.retain(1, "a".to_string());
        a.retain(2, "b".to_string());
        b.retain(1, "a".to_string());
        b.retain(2, "b".to_string());

        assert_eq!(a.take_lines(), ["a"]);
        assert_eq!(b.take_lines(), ["b"]);
    }

    #[test]
    fn debugger_events_are_joined_by_line_and_stream() {
        let raw = [
            ("stdout", "a"),
            ("stdout", "b"),
            ("stdout", "\n"),
            ("stdout", "\n"),
            ("stderr", "err"),
            ("stderr", "\n"),
            ("stdout", "tail"),
            ("stderr", "other"),
        ];
        let events = raw
            .map(|(stream, text)| PromiseOutputEvent {
                stream,
                text: text.to_string(),
            })
            .into();
        let lines: Vec<_> = events_by_line(events)
            .into_iter()
            .map(|line| (line.stream, line.text))
            .collect();
        assert_eq!(
            lines,
            [
                ("stdout", "ab".to_string()),
                ("stdout", String::new()),
                ("stderr", "err".to_string()),
                ("stdout", "tail".to_string()),
                ("stderr", "other".to_string()),
            ]
        );
    }

    #[test]
    fn captures_buffer_partial_writes_until_newline() {
        let cap = PromiseOutputCapture::new();
        cap.set_root(1);
        cap.retain(1, "a".to_string());
        cap.retain(1, "b".to_string());
        cap.retain(1, "\n".to_string());
        cap.retain(1, "c\nd".to_string());
        assert_eq!(cap.take_lines(), ["ab", "c", "d"]);
    }
}
