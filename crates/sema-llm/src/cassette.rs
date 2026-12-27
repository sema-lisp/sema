//! LLM cassettes — record/replay for deterministic, keyless LLM testing & demos.
//!
//! A cassette intercepts completions at a seam *below* the OpenTelemetry span, the
//! response cache, and usage/cost accounting (all of which live in `do_complete`),
//! and *above* the real provider. That layering is deliberate:
//!
//! - **OTel:** a replayed call still flows through `do_complete`, so it emits the
//!   same `chat` span — populated from the *recorded* model/usage. Replayed traces
//!   look like real ones.
//! - **Usage/cost:** a replay returns the recorded [`Usage`] (including prompt-cache
//!   tokens), so `track_usage`, budgets, and cost math all exercise deterministically.
//!   This is distinct from a *cache hit*, which reports zero usage (no call was
//!   "made"); a replay is a stand-in for a real call, so it carries real numbers.
//! - **Response cache:** the cassette sits below the cache. To avoid a cache hit
//!   short-circuiting before the tape is consulted, `with-cassette` disables the
//!   response cache for its dynamic extent.
//!
//! The tape stores only the *response* keyed by a hash of the request — never the
//! request body, API keys, or headers — so redaction is guaranteed by construction.

use crate::types::{ChatResponse, ToolCall, Usage};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// How a cassette behaves on each call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CassetteMode {
    /// Always hit the real provider AND append each interaction to the tape.
    Record,
    /// Never hit the provider; serve from the tape. A miss is a hard error.
    Replay,
    /// Replay if the tape has the call, else record it (the dev/test default).
    Auto,
}

impl CassetteMode {
    /// Parse `record` / `replay` / `auto` (case-insensitive). Unknown => `Auto`.
    pub fn parse(s: &str) -> CassetteMode {
        match s.trim().to_ascii_lowercase().as_str() {
            "record" => CassetteMode::Record,
            "replay" => CassetteMode::Replay,
            _ => CassetteMode::Auto,
        }
    }
}

/// One recorded interaction. Serializable on its own (the core LLM types don't
/// derive serde), holding exactly what's needed to rebuild a [`ChatResponse`].
/// No request content is stored — only its hash `key` — so no prompt text, API
/// key, or header can ever land on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TapeEntry {
    /// Tape format version (migration hook).
    pub v: u32,
    /// Interaction kind — `"complete"`, `"stream"`, `"embed"`, `"mcp-connect"`,
    /// `"mcp-tools"`, or `"mcp-call"`.
    pub kind: String,
    /// Request hash (the matching key).
    pub key: String,
    pub content: String,
    /// Provider that served the interaction. An empty value marks a legacy tape
    /// entry, which an active policy rejects.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default = "default_role")]
    pub role: String,
    pub model: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub prompt_tokens: u32,
    #[serde(default)]
    pub completion_tokens: u32,
    #[serde(default)]
    pub cache_read_input_tokens: u32,
    #[serde(default)]
    pub cache_creation_input_tokens: u32,
    /// For `kind:"stream"` — the recorded text chunks in order. Replay feeds these
    /// to the caller's `on_chunk` to reproduce the same boundaries.
    #[serde(default)]
    pub chunks: Vec<String>,
    /// For `kind:"embed"` — the recorded embedding vectors (one per input text).
    #[serde(default)]
    pub embeddings: Vec<Vec<f64>>,
    /// For `kind:"mcp-connect"`, `"mcp-tools"`, or `"mcp-call"` — the recorded
    /// MCP JSON payload (`initialize` result, `tools/list` array, or `tools/call` result).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_result: Option<serde_json::Value>,
}

fn default_role() -> String {
    "assistant".to_string()
}

impl TapeEntry {
    /// Build a tape entry from a live response under `key`.
    pub fn from_response(key: &str, provider: &str, resp: &ChatResponse) -> TapeEntry {
        TapeEntry {
            v: 1,
            kind: "complete".to_string(),
            key: key.to_string(),
            content: resp.content.clone(),
            provider: provider.to_string(),
            role: resp.role.clone(),
            model: resp.model.clone(),
            tool_calls: resp.tool_calls.clone(),
            stop_reason: resp.stop_reason.clone(),
            prompt_tokens: resp.usage.prompt_tokens,
            completion_tokens: resp.usage.completion_tokens,
            cache_read_input_tokens: resp.usage.cache_read_input_tokens,
            cache_creation_input_tokens: resp.usage.cache_creation_input_tokens,
            chunks: Vec::new(),
            embeddings: Vec::new(),
            mcp_result: None,
        }
    }

    /// Tape entry for an MCP interaction (`"mcp-connect"`, `"mcp-tools"`, or
    /// `"mcp-call"`): the recorded JSON payload, keyed by a hash of the server
    /// identity (plus tool + arguments for `mcp-call`).
    pub fn from_mcp(kind: &str, key: &str, result: &serde_json::Value) -> TapeEntry {
        TapeEntry {
            v: 1,
            kind: kind.to_string(),
            key: key.to_string(),
            content: String::new(),
            provider: String::new(),
            role: default_role(),
            model: String::new(),
            tool_calls: Vec::new(),
            stop_reason: None,
            prompt_tokens: 0,
            completion_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            chunks: Vec::new(),
            embeddings: Vec::new(),
            mcp_result: Some(result.clone()),
        }
    }

    /// Tape entry for an MCP `tools/call`: the recorded result JSON, keyed by a
    /// hash of the server identity + tool + arguments.
    pub fn from_mcp_call(key: &str, result: &serde_json::Value) -> TapeEntry {
        Self::from_mcp("mcp-call", key, result)
    }

    /// Tape entry for a streamed completion: the chunk sequence plus the final response.
    pub fn from_stream(
        key: &str,
        provider: &str,
        chunks: &[String],
        resp: &ChatResponse,
    ) -> TapeEntry {
        let mut entry = TapeEntry::from_response(key, provider, resp);
        entry.kind = "stream".to_string();
        entry.chunks = chunks.to_vec();
        entry
    }

    /// Tape entry for an embeddings call: the vectors plus the model and input tokens.
    pub fn from_embed(
        key: &str,
        provider: &str,
        model: &str,
        embeddings: &[Vec<f64>],
        prompt_tokens: u32,
    ) -> TapeEntry {
        TapeEntry {
            v: 1,
            kind: "embed".to_string(),
            key: key.to_string(),
            content: String::new(),
            provider: provider.to_string(),
            role: default_role(),
            model: model.to_string(),
            tool_calls: Vec::new(),
            stop_reason: None,
            prompt_tokens,
            completion_tokens: 0,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            chunks: Vec::new(),
            embeddings: embeddings.to_vec(),
            mcp_result: None,
        }
    }

    /// Reconstruct a [`ChatResponse`] for replay, carrying the recorded usage so
    /// cost/budget accounting runs deterministically.
    pub fn to_response(&self) -> ChatResponse {
        ChatResponse {
            content: self.content.clone(),
            role: self.role.clone(),
            model: self.model.clone(),
            tool_calls: self.tool_calls.clone(),
            usage: Usage {
                prompt_tokens: self.prompt_tokens,
                completion_tokens: self.completion_tokens,
                model: self.model.clone(),
                cache_read_input_tokens: self.cache_read_input_tokens,
                cache_creation_input_tokens: self.cache_creation_input_tokens,
            },
            stop_reason: self.stop_reason.clone(),
        }
    }
}

/// An in-memory tape (NDJSON on disk: one [`TapeEntry`] per line, diffable and
/// appendable). Keyed lookup serves the first entry recorded under a key.
#[derive(Debug, Clone, Default)]
pub struct Tape {
    entries: Vec<TapeEntry>,
}

impl Tape {
    /// Load a tape from an NDJSON file. A missing file yields an empty tape (the
    /// normal first-run/record case). Malformed lines are skipped.
    pub fn load(path: &Path) -> Tape {
        crate::builtins::note_off_quantum_fs("cassette tape load");
        let mut tape = Tape::default();
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<TapeEntry>(line) {
                    tape.entries.push(entry);
                }
            }
        }
        tape
    }

    /// Serialize the tape as NDJSON, creating parent directories as needed. MUST run
    /// off the runtime quantum (used by the host path and in-crate tests).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::builtins::note_off_quantum_fs("cassette tape save");
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut out = String::new();
        for entry in &self.entries {
            out.push_str(&serde_json::to_string(entry).unwrap_or_default());
            out.push('\n');
        }
        sema_core::fs::AtomicFile::write_through(path, out.as_bytes())
    }

    /// First entry recorded under `key`, if any.
    pub fn lookup(&self, key: &str) -> Option<&TapeEntry> {
        self.entries.iter().find(|e| e.key == key)
    }

    pub fn has(&self, key: &str) -> bool {
        self.entries.iter().any(|e| e.key == key)
    }

    pub fn record(&mut self, entry: TapeEntry) {
        self.entries.push(entry);
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A loaded cassette: mode + tape + the file it flushes to.
#[derive(Debug, Clone)]
pub struct Cassette {
    pub mode: CassetteMode,
    pub path: PathBuf,
    pub tape: Tape,
    /// Whether the tape gained entries since load (so save is meaningful).
    pub dirty: bool,
    /// Entries already present on disk or appended by this cassette instance.
    persisted_entries: usize,
}

/// What a call should do, decided up front so the tape borrow is never held across
/// the (possibly re-entrant) real provider call. The kind-specific payload (response,
/// stream chunks, or embeddings) is read off the returned [`TapeEntry`] by the caller.
pub enum Decision {
    /// Serve this recorded entry (replay / auto-hit). Boxed — a `TapeEntry` is large
    /// relative to the other variants.
    Replay(Box<TapeEntry>),
    /// `:replay` mode with no matching entry — a hard error (surfaces prompt drift).
    Miss(String),
    /// Call the real provider, then record the result.
    Record,
}

impl Cassette {
    pub fn load(path: PathBuf, mode: CassetteMode) -> Cassette {
        let tape = Tape::load(&path);
        Cassette::from_tape(path, mode, tape)
    }

    /// Build a cassette around an ALREADY-loaded tape. The runtime path offloads the
    /// `Tape::load` disk read to the blocking tier (so the quantum never touches the
    /// filesystem) and reconstructs the cassette here on the VM thread.
    pub fn from_tape(path: PathBuf, mode: CassetteMode, tape: Tape) -> Cassette {
        let persisted_entries = tape.len();
        Cassette {
            mode,
            path,
            tape,
            dirty: false,
            persisted_entries,
        }
    }

    /// Decide how to handle a call for `key` based on mode + tape contents. Used by
    /// the complete, stream, and embed seams alike.
    pub fn decide(&self, key: &str) -> Decision {
        match self.mode {
            CassetteMode::Replay => match self.tape.lookup(key) {
                Some(e) => Decision::Replay(Box::new(e.clone())),
                None => Decision::Miss(key.to_string()),
            },
            CassetteMode::Auto => match self.tape.lookup(key) {
                Some(e) => Decision::Replay(Box::new(e.clone())),
                None => Decision::Record,
            },
            CassetteMode::Record => Decision::Record,
        }
    }

    /// Append a recorded interaction (complete / stream / embed) to the tape.
    pub fn record_entry(&mut self, entry: TapeEntry) {
        self.tape.record(entry);
        self.dirty = true;
    }

    /// Append only this instance's newly recorded entries. Independent task scopes
    /// may load the same path before either finishes; append-only persistence keeps
    /// both sets of entries instead of letting the last full-file rewrite win. MUST
    /// run off the runtime quantum — the runtime routes this through
    /// `take_pending_append` + a blocking-tier [`append_ndjson`] instead.
    pub fn save(&mut self) -> std::io::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let encoded = self.render_pending();
        append_ndjson(&self.path, &encoded)?;
        self.persisted_entries = self.tape.len();
        self.dirty = false;
        Ok(())
    }

    /// Render this instance's not-yet-persisted entries as NDJSON (no filesystem
    /// access). Bounded by the entries appended since load.
    fn render_pending(&self) -> String {
        let mut encoded = String::new();
        for entry in self.tape.entries.iter().skip(self.persisted_entries) {
            encoded.push_str(&serde_json::to_string(entry).unwrap_or_default());
            encoded.push('\n');
        }
        encoded
    }

    /// The VM-thread half of an off-quantum save: render the pending NDJSON (bounded)
    /// and mark it persisted, handing the `(path, bytes)` to a blocking-tier writer
    /// that performs the [`append_ndjson`]. Returns `None` when nothing is pending.
    /// Because the append is fire-and-forget best-effort (the tape's existing trust
    /// model), the entries are marked persisted up front so a later `save`/drop is a
    /// no-op rather than a double append.
    pub fn take_pending_append(&mut self) -> Option<(PathBuf, String)> {
        if !self.dirty {
            return None;
        }
        let encoded = self.render_pending();
        self.persisted_entries = self.tape.len();
        self.dirty = false;
        Some((self.path.clone(), encoded))
    }
}

/// Append `encoded` NDJSON to `path`, quarantining any incomplete trailing line so a
/// retry begins on a fresh line (`Tape::load` skips the quarantined prefix). This is
/// the single filesystem site for cassette persistence and MUST run OFF the runtime
/// quantum: the VM thread renders via [`Cassette::take_pending_append`] and a
/// blocking-tier worker (or the host thread) performs this append.
pub fn append_ndjson(path: &Path, encoded: &str) -> std::io::Result<()> {
    crate::builtins::note_off_quantum_fs("cassette append");
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    let file_len = file.metadata()?.len();
    if file_len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut tail = [0_u8; 1];
        file.read_exact(&mut tail)?;
        if tail[0] != b'\n' {
            // A prior append may have written a prefix before returning an error.
            // Isolate that malformed tail so this retry begins on a fresh NDJSON line.
            file.write_all(b"\n")?;
        }
    }
    file.write_all(encoded.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(content: &str, prompt: u32, completion: u32) -> ChatResponse {
        ChatResponse {
            content: content.to_string(),
            role: "assistant".to_string(),
            model: "fake-model".to_string(),
            tool_calls: vec![],
            usage: Usage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                model: "fake-model".to_string(),
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            },
            stop_reason: Some("end".to_string()),
        }
    }

    #[test]
    fn mcp_call_round_trips_through_the_tape() {
        let path = std::env::temp_dir().join(format!(
            "sema-cassette-mcp-{}-{}/tape.ndjson",
            std::process::id(),
            line!()
        ));
        let result = serde_json::json!({"content": [{"type": "text", "text": "hi"}]});

        let mut rec = Cassette::load(path.clone(), CassetteMode::Record);
        rec.record_entry(TapeEntry::from_mcp_call("mcpkey", &result));
        rec.save().unwrap();

        // Reloaded from disk in replay mode → serves the recorded result.
        let replay = Cassette::load(path, CassetteMode::Replay);
        match replay.decide("mcpkey") {
            Decision::Replay(entry) => {
                assert_eq!(entry.kind, "mcp-call");
                assert_eq!(entry.mcp_result.as_ref(), Some(&result));
            }
            _ => panic!("expected a replay hit for the recorded mcp-call"),
        }
        assert!(matches!(replay.decide("absent"), Decision::Miss(_)));
    }

    #[test]
    fn entry_round_trips_response_with_usage() {
        let r = resp("hello", 12, 34);
        let e = TapeEntry::from_response("k1", "fake", &r);
        let back = e.to_response();
        assert_eq!(back.content, "hello");
        assert_eq!(back.usage.prompt_tokens, 12);
        assert_eq!(back.usage.completion_tokens, 34);
        assert_eq!(back.model, "fake-model");
    }

    #[test]
    fn replay_mode_misses_are_hard_errors() {
        let cass = Cassette {
            mode: CassetteMode::Replay,
            path: PathBuf::from("/tmp/none.jsonl"),
            tape: Tape::default(),
            dirty: false,
            persisted_entries: 0,
        };
        assert!(matches!(cass.decide("missing"), Decision::Miss(_)));
    }

    #[test]
    fn auto_records_on_miss_then_replays() {
        let mut cass = Cassette {
            mode: CassetteMode::Auto,
            path: PathBuf::from("/tmp/none.jsonl"),
            tape: Tape::default(),
            dirty: false,
            persisted_entries: 0,
        };
        assert!(matches!(cass.decide("k"), Decision::Record));
        cass.record_entry(TapeEntry::from_response(
            "k",
            "fake",
            &resp("recorded", 5, 6),
        ));
        match cass.decide("k") {
            Decision::Replay(e) => {
                let r = e.to_response();
                assert_eq!(r.content, "recorded");
                assert_eq!(r.usage.completion_tokens, 6);
            }
            _ => panic!("expected replay after record"),
        }
    }

    #[test]
    fn independently_loaded_recorders_append_without_lost_updates() {
        let path = std::env::temp_dir().join(format!(
            "sema-cassette-concurrent-{}-{}/tape.ndjson",
            std::process::id(),
            line!()
        ));
        let mut first = Cassette::load(path.clone(), CassetteMode::Record);
        let mut second = Cassette::load(path.clone(), CassetteMode::Record);
        first.record_entry(TapeEntry::from_response("first", "fake", &resp("a", 1, 1)));
        second.record_entry(TapeEntry::from_response("second", "fake", &resp("b", 1, 1)));

        first.save().expect("append first task's entry");
        second.save().expect("append second task's entry");

        let replay = Cassette::load(path.clone(), CassetteMode::Replay);
        assert!(matches!(replay.decide("first"), Decision::Replay(_)));
        assert!(matches!(replay.decide("second"), Decision::Replay(_)));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn append_quarantines_an_incomplete_tail_before_retrying() {
        let path = std::env::temp_dir().join(format!(
            "sema-cassette-partial-{}-{}/tape.ndjson",
            std::process::id(),
            line!()
        ));
        let mut cassette = Cassette::load(path.clone(), CassetteMode::Record);
        cassette.record_entry(TapeEntry::from_response(
            "survives-retry",
            "fake",
            &resp("answer", 1, 1),
        ));

        std::fs::create_dir_all(path.parent().expect("tape parent")).unwrap();
        std::fs::write(&path, br#"{"v":1,"kind":"complete""#).unwrap();
        cassette.save().expect("retry append succeeds");

        let replay = Cassette::load(path.clone(), CassetteMode::Replay);
        assert!(matches!(
            replay.decide("survives-retry"),
            Decision::Replay(_)
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn take_pending_append_renders_and_marks_persisted() {
        let path = std::env::temp_dir().join(format!(
            "sema-cassette-pending-{}-{}/tape.ndjson",
            std::process::id(),
            line!()
        ));
        let mut cass = Cassette::load(path.clone(), CassetteMode::Record);
        cass.record_entry(TapeEntry::from_response("k", "fake", &resp("v", 1, 1)));

        // The VM-thread half renders the pending NDJSON and marks it persisted.
        let (rendered_path, encoded) = cass.take_pending_append().expect("pending entry");
        assert_eq!(rendered_path, path);
        assert!(encoded.contains("\"key\":\"k\""));
        assert!(
            cass.take_pending_append().is_none(),
            "entries are marked persisted, so a second render yields nothing"
        );

        // The rendered bytes append (the off-quantum writer's half) and reload cleanly.
        append_ndjson(&path, &encoded).expect("append rendered bytes");
        let replay = Cassette::load(path.clone(), CassetteMode::Replay);
        assert!(matches!(replay.decide("k"), Decision::Replay(_)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn tape_ndjson_round_trips_through_disk() {
        let dir = std::env::temp_dir().join(format!("sema-cassette-test-{}", std::process::id()));
        let path = dir.join("tape.jsonl");
        let mut tape = Tape::default();
        tape.record(TapeEntry::from_response("a", "fake", &resp("one", 1, 2)));
        tape.record(TapeEntry::from_response("b", "fake", &resp("two", 3, 4)));
        tape.save(&path).unwrap();

        let loaded = Tape::load(&path);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.lookup("b").unwrap().content, "two");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
