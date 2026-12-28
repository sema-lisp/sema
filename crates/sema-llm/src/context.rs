//! Long-context management for the agent loop:
//! - entry tool-result bounding (inline head+tail truncation)
//! - hybrid context token measurement (provider-reported usage + conservative trailing delta)
//! - provider context-overflow detection (error text and silent overflow)
//! - correlation-safe history compaction (cache-reusing live prefix + flat-text progressive shrink)
//! - output-limit fitting against remaining context room

use crate::types::{
    is_max_tokens_stop, ChatMessage, ChatRequest, ChatResponse, ContentBlock, MessageContent,
    PromptCacheMode, ToolSchema, Usage,
};

/// Default per-tool-result byte limit applied on entry to agent history (50 KiB).
pub const DEFAULT_MAX_TOOL_RESULT_BYTES: usize = 50 * 1024;

/// Default per-tool-result line limit applied on entry to agent history.
pub const DEFAULT_MAX_TOOL_RESULT_LINES: usize = 2_000;

/// Default recent-history token budget preserved verbatim across compaction.
pub const DEFAULT_KEEP_RECENT_TOKENS: u32 = 20_000;

/// Minimum token headroom reserved between the proactive compaction threshold and
/// the model's effective input window.
pub const MIN_COMPACTION_BUFFER_TOKENS: u32 = 16_384;

/// Maximum reactive compact-and-retry attempts per agent turn on context overflow.
pub const MAX_OVERFLOW_RETRIES: usize = 2;

/// Marker prefix identifying a compacted checkpoint message at the front of history.
pub const COMPACTION_MARKER_PREFIX: &str = "[Compacted conversation summary]";

/// Synthetic assistant acknowledgement inserted after a checkpoint when the first
/// kept message has `role == "user"` so strict user/assistant alternation holds.
const COMPACTION_ACK_TEXT: &str = "Understood. Continuing with the task using this checkpoint.";

/// Progressive budget ratios used by flat-text compaction fallback when the
/// live-prefix summary or an earlier flat summary exceeds the context window.
pub const SHRINK_RATIOS: [f64; 4] = [0.85, 0.70, 0.50, 0.35];

/// Approximate character equivalent for one inline image block (~1,200 tokens at 4 chars/token).
const IMAGE_BLOCK_CHAR_ESTIMATE: usize = 4_800;

/// Minimum output token budget preserved when fitting `max_tokens` to remaining context.
const MIN_FITTED_OUTPUT_TOKENS: u32 = 1_024;

/// Inline size limits applied to tool results before appending them to conversation history.
/// `None` disables that axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolResultBounds {
    pub max_bytes: Option<usize>,
    pub max_lines: Option<usize>,
}

impl Default for ToolResultBounds {
    fn default() -> Self {
        Self {
            max_bytes: Some(DEFAULT_MAX_TOOL_RESULT_BYTES),
            max_lines: Some(DEFAULT_MAX_TOOL_RESULT_LINES),
        }
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Bound a tool result string inline using head+tail truncation so the start
/// (headers, setup) and end (stack traces, totals, final status) survive while
/// middle bulk is replaced with an explicit omitted-size marker.
///
/// Returns `text` unchanged when both byte and line counts are within `bounds`.
pub fn truncate_tool_result(text: &str, bounds: ToolResultBounds) -> String {
    let total_bytes = text.len();
    let total_lines = if text.is_empty() {
        0
    } else {
        text.lines().count()
    };

    let over_bytes = bounds.max_bytes.is_some_and(|limit| total_bytes > limit);
    let over_lines = bounds.max_lines.is_some_and(|limit| total_lines > limit);
    if !over_bytes && !over_lines {
        return text.to_string();
    }

    // First select head and tail slices respecting the line cap when set.
    let (mut head, mut tail) = if let Some(max_lines) = bounds.max_lines {
        if total_lines > max_lines && max_lines >= 2 {
            let lines: Vec<&str> = text.lines().collect();
            let head_n = max_lines / 2;
            let tail_n = max_lines - head_n;
            let head_str = lines[..head_n].join("\n");
            let tail_str = lines[lines.len() - tail_n..].join("\n");
            (head_str, tail_str)
        } else if total_lines > max_lines {
            let first = text.lines().next().unwrap_or("");
            (first.to_string(), String::new())
        } else {
            // Only over bytes: split the raw text into head/tail below.
            (text.to_string(), String::new())
        }
    } else {
        (text.to_string(), String::new())
    };

    // Enforce the byte cap on the kept head+tail budget, keeping head and tail
    // balanced and slicing only on UTF-8 character boundaries.
    if let Some(max_bytes) = bounds.max_bytes {
        // Reserve room for the truncation marker (~120 bytes) when budget allows.
        let marker_reserve = 128usize.min(max_bytes / 4);
        let content_budget = max_bytes.saturating_sub(marker_reserve).max(16);
        let head_budget = content_budget / 2;
        let tail_budget = content_budget - head_budget;

        if tail.is_empty() && head.len() > content_budget {
            let head_end = floor_char_boundary(&head, head_budget);
            let tail_start = ceil_char_boundary(&head, head.len().saturating_sub(tail_budget));
            if tail_start > head_end {
                let tail_part = head[tail_start..].to_string();
                head.truncate(head_end);
                tail = tail_part;
            } else {
                head.truncate(floor_char_boundary(&head, content_budget));
            }
        } else if head.len() + tail.len() > content_budget {
            if head.len() > head_budget {
                head.truncate(floor_char_boundary(&head, head_budget));
            }
            if tail.len() > tail_budget {
                let start = ceil_char_boundary(&tail, tail.len().saturating_sub(tail_budget));
                tail = tail[start..].to_string();
            }
        }
    }

    let kept_bytes = head.len() + tail.len();
    let kept_lines = head.lines().count()
        + if tail.is_empty() {
            0
        } else {
            tail.lines().count()
        };
    let omitted_bytes = total_bytes.saturating_sub(kept_bytes);
    let omitted_lines = total_lines.saturating_sub(kept_lines);

    let marker = format!(
        "\n\n[... truncated {omitted_bytes} bytes / {omitted_lines} lines of {total_bytes} bytes / {total_lines} lines total ...]\n\n"
    );
    if tail.is_empty() {
        format!("{head}{marker}")
    } else {
        format!("{head}{marker}{tail}")
    }
}

/// True when `provider` (or `model` when provider is unknown) reports cache tokens
/// separately from `prompt_tokens` (Anthropic) rather than as a subset (OpenAI/Gemini/etc.).
pub fn is_additive_cache_provider(provider: &str, model: &str) -> bool {
    provider == "anthropic"
        || (provider.is_empty()
            && (model.starts_with("claude-") || model.starts_with("anthropic/claude-")))
}

/// Total input tokens consumed by a provider request, handling Anthropic's
/// additive cache counters vs OpenAI/Gemini's inclusive `prompt_tokens`.
pub fn total_input_tokens(provider: &str, usage: &Usage) -> u32 {
    if is_additive_cache_provider(provider, &usage.model) {
        usage
            .prompt_tokens
            .saturating_add(usage.cache_read_input_tokens)
            .saturating_add(usage.cache_creation_input_tokens)
    } else {
        usage.prompt_tokens
    }
}

/// Conservative character count for a single `ChatMessage`.
pub fn estimate_message_chars(msg: &ChatMessage) -> usize {
    let mut chars = msg.role.len() + 16;
    match &msg.content {
        MessageContent::Text(s) => chars += s.len(),
        MessageContent::Blocks(blocks) => {
            for b in blocks {
                match b {
                    ContentBlock::Text { text } => chars += text.len(),
                    ContentBlock::Image { .. } => chars += IMAGE_BLOCK_CHAR_ESTIMATE,
                }
            }
        }
    }
    for tc in &msg.tool_calls {
        chars += tc.id.len() + tc.name.len() + 24;
        if let Ok(s) = serde_json::to_string(&tc.arguments) {
            chars += s.len();
        }
    }
    if let Some(id) = &msg.tool_call_id {
        chars += id.len();
    }
    if let Some(name) = &msg.tool_name {
        chars += name.len();
    }
    chars
}

/// Estimate character size of system prompt + tool schema definitions.
pub fn estimate_overhead_chars(system: Option<&str>, tools: &[ToolSchema]) -> usize {
    let mut chars = system.map_or(0, str::len);
    for t in tools {
        chars += t.name.len() + t.description.len() + 32;
        if let Ok(s) = serde_json::to_string(&t.parameters) {
            chars += s.len();
        }
    }
    chars
}

/// Convert character count to a conservative token estimate (`ceil(chars / 4 * 1.15)`).
pub fn estimate_tokens_from_chars(chars: usize) -> u32 {
    ((chars as f64 / 4.0) * 1.15).ceil() as u32
}

/// Hybrid context token tracker: anchors on the last provider-reported input token
/// count and adds a conservative estimate (`chars / 4 * 1.15`) for messages appended
/// after that measured request.
#[derive(Debug, Clone, Default)]
pub struct ContextTracker {
    last_measured_input_tokens: u32,
    last_measured_msg_idx: usize,
    has_measurement: bool,
}

impl ContextTracker {
    /// Record provider-reported usage for a request that contained `sent_msg_count` messages.
    pub fn record_usage(&mut self, provider: &str, usage: &Usage, sent_msg_count: usize) {
        let measured = total_input_tokens(provider, usage);
        if measured > 0 {
            self.last_measured_input_tokens = measured;
            self.last_measured_msg_idx = sent_msg_count;
            self.has_measurement = true;
        }
    }

    /// Reset measurement anchor after compaction rewrites message history.
    pub fn reset(&mut self) {
        self.last_measured_input_tokens = 0;
        self.last_measured_msg_idx = 0;
        self.has_measurement = false;
    }

    /// Estimate total input tokens that the next request with `system`, `tools`,
    /// and `messages` will consume.
    pub fn estimate_context_tokens(
        &self,
        system: Option<&str>,
        tools: &[ToolSchema],
        messages: &[ChatMessage],
    ) -> u32 {
        if self.has_measurement && self.last_measured_msg_idx <= messages.len() {
            let trailing_chars: usize = messages[self.last_measured_msg_idx..]
                .iter()
                .map(estimate_message_chars)
                .sum();
            self.last_measured_input_tokens
                .saturating_add(estimate_tokens_from_chars(trailing_chars))
        } else {
            let msg_chars: usize = messages.iter().map(estimate_message_chars).sum();
            let overhead = estimate_overhead_chars(system, tools);
            estimate_tokens_from_chars(overhead + msg_chars)
        }
    }
}

/// Detect provider error strings that indicate the request exceeded the model's
/// context window across Anthropic, OpenAI, Azure, Gemini, xAI, Mistral, Groq,
/// Moonshot, Ollama, OpenRouter, and vLLM.
pub fn is_context_overflow_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "prompt is too long",
        "input is too long for requested model",
        "exceeds the context window",
        "maximum context length",
        "context_length_exceeded",
        "context length exceeded",
        "input token count",
        "exceeds the maximum number of tokens",
        "token count exceeds",
        "reduce the length of the messages",
        "maximum prompt length",
        "exceeded model token limit",
        "context size has been exceeded",
        "prompt too long",
        "too many tokens",
        "exceeds maximum input length",
        "input tokens exceed",
        "tokens exceed the maximum",
        "context window exceeded",
        "request exceeds the maximum size",
        "request_too_large",
    ];
    if PATTERNS.iter().any(|pat| lower.contains(pat)) {
        return true;
    }
    // HTTP 413 Payload Too Large or Groq/gateway "request too large" carrying token/size context.
    if lower.contains("413")
        && (lower.contains("too large")
            || lower.contains("payload")
            || lower.contains("token")
            || lower.contains("entity"))
    {
        return true;
    }
    lower.contains("request too large") && (lower.contains("token") || lower.contains("limit"))
}

/// True when a compaction summary call failed with an error that shrinking the
/// input transcript can fix (overflow or 400/413 payload error).
pub fn is_compaction_retryable_error(err: &str) -> bool {
    if is_context_overflow_error(err) {
        return true;
    }
    let lower = err.to_ascii_lowercase();
    lower.contains("api error: 413")
        || (lower.contains("api error: 400")
            && (lower.contains("token") || lower.contains("length") || lower.contains("size")))
}

/// Detect silent context overflow where a provider returns HTTP 200 after
/// silently truncating or failing to emit output because input filled the window.
pub fn is_silent_context_overflow(
    provider: &str,
    resp: &ChatResponse,
    input_window: Option<u32>,
) -> bool {
    let Some(window) = input_window else {
        return false;
    };
    let measured = total_input_tokens(provider, &resp.usage);
    if measured > window {
        return true;
    }
    let near_full = (window as f64 * 0.99) as u32;
    is_max_tokens_stop(resp.stop_reason.as_deref())
        && resp.content.is_empty()
        && resp.tool_calls.is_empty()
        && resp.usage.completion_tokens == 0
        && measured >= near_full
}

/// Compute the proactive compaction threshold for an effective `input_window`.
/// Reserves `max(15% of window, 16_384)` tokens unless `explicit_compact_at` is set.
/// For small windows (such as tests with 4K–16K windows), falls back to 80% of window.
pub fn compute_compact_threshold(input_window: u32, explicit_compact_at: Option<u32>) -> u32 {
    if let Some(explicit) = explicit_compact_at {
        return explicit;
    }
    let pct_buffer = (input_window as f64 * 0.15).ceil() as u32;
    let buffer = pct_buffer.max(MIN_COMPACTION_BUFFER_TOKENS);
    if input_window > buffer {
        input_window - buffer
    } else {
        ((input_window as f64) * 0.80).floor().max(1.0) as u32
    }
}

/// Fit an explicit `max_tokens` request to remaining context room, reserving 1%
/// headroom and flooring at 1,024 tokens so small outputs stay possible.
pub fn fit_output_tokens(
    requested: Option<u32>,
    estimated_input: u32,
    input_window: Option<u32>,
) -> Option<u32> {
    let req = requested?;
    let Some(window) = input_window else {
        return Some(req);
    };
    let headroom = (window as f64 * 0.01).ceil() as u32;
    let remaining = window
        .saturating_sub(estimated_input)
        .saturating_sub(headroom);
    if remaining >= req {
        Some(req)
    } else {
        Some(remaining.max(MIN_FITTED_OUTPUT_TOKENS).min(req))
    }
}

/// Selected history cut point for correlation-safe compaction.
/// `messages[..cut_index]` is summarized; `messages[cut_index..]` is preserved verbatim.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutDecision {
    pub cut_index: usize,
    /// True when the cut splits a single long user turn (cutting at an assistant
    /// message whose preceding user turn started at `turn_start_index`).
    pub is_split_turn: bool,
    pub turn_start_index: Option<usize>,
}

/// Find the cut point separating messages to compact (`..cut_index`) from recent
/// messages to keep verbatim (`cut_index..`).
///
/// Valid interior cut points are ONLY `user` or `assistant` messages past any
/// existing leading checkpoint (never `role == "tool"`). Cutting at
/// `assistant(tool_calls)` keeps all its following `tool` results together so
/// tool-call correlation is never broken.
///
/// Every compaction must drop a meaningful portion (>= 20% of estimated chars)
/// of history. When no interior cut can do so (for example a single oversized
/// tool-result turn or a single giant user message), escalates to full-history
/// compaction (`cut_index == messages.len()`).
pub fn find_cut_point(
    messages: &[ChatMessage],
    keep_recent_tokens: u32,
    force: bool,
) -> Option<CutDecision> {
    if messages.is_empty() || (!force && messages.len() < 2) {
        return None;
    }

    // Never cut right after an already-compacted checkpoint (plus its optional
    // alternation ack), which would re-summarize the checkpoint alone and drop 0 turns.
    let min_cut = if extract_prior_checkpoint(messages).is_some() {
        if messages.get(1).is_some_and(|m| {
            m.role == "assistant" && m.content.as_text() == Some(COMPACTION_ACK_TEXT)
        }) {
            3
        } else {
            2
        }
    } else {
        1
    };

    // Valid interior cut indices satisfy min_cut <= i < messages.len() and role != "tool".
    let is_valid_cut = |i: usize| i >= min_cut && i < messages.len() && messages[i].role != "tool";

    let msg_chars: Vec<usize> = messages.iter().map(estimate_message_chars).collect();
    let total_chars: usize = msg_chars.iter().sum();
    let prefix_chars = |cut: usize| -> usize { msg_chars[..cut].iter().sum() };
    let drops_enough = |cut: usize| -> bool {
        total_chars == 0 || prefix_chars(cut).saturating_mul(5) >= total_chars
    };

    let mut accumulated: u32 = 0;
    let mut chosen: Option<usize> = None;

    for i in (min_cut..messages.len()).rev() {
        accumulated = accumulated.saturating_add(estimate_tokens_from_chars(msg_chars[i]));
        if is_valid_cut(i) && accumulated >= keep_recent_tokens {
            chosen = Some(i);
            break;
        }
    }

    // If keeping `keep_recent_tokens` leaves no interior cut, pick the latest valid
    // interior cut (after trying half keep_recent in proactive mode).
    let interior_cut = match chosen {
        Some(i) => Some(i),
        None if force => (min_cut..messages.len()).rev().find(|&i| is_valid_cut(i)),
        None => {
            let half_keep = keep_recent_tokens / 2;
            let mut acc2 = 0u32;
            let mut fallback = None;
            for i in (min_cut..messages.len()).rev() {
                acc2 = acc2.saturating_add(estimate_tokens_from_chars(msg_chars[i]));
                if is_valid_cut(i) && acc2 >= half_keep {
                    fallback = Some(i);
                    break;
                }
            }
            fallback.or_else(|| (min_cut..messages.len()).rev().find(|&i| is_valid_cut(i)))
        }
    };

    // Ensure the chosen interior cut drops a meaningful fraction (>= 20%) of history;
    // otherwise advance to the earliest later valid cut that does.
    let meaningful_interior = interior_cut.and_then(|cut| {
        if drops_enough(cut) {
            Some(cut)
        } else {
            ((cut + 1)..messages.len()).find(|&i| is_valid_cut(i) && drops_enough(i))
        }
    });

    // When no interior cut can meaningfully shrink history (for example a single
    // oversized tool-call turn or single giant user prompt), compact full history.
    let cut_index = match meaningful_interior {
        Some(i) => i,
        None => {
            if !force && messages.len() <= min_cut {
                return None;
            }
            messages.len()
        }
    };

    let (is_split_turn, turn_start_index) =
        if cut_index >= messages.len() || messages[cut_index].role == "user" {
            (false, None)
        } else {
            // Cutting inside a user turn at an assistant boundary: find the user message
            // that opened this turn so the summary knows the active user goal.
            let turn_start = (0..cut_index).rev().find(|&i| messages[i].role == "user");
            (turn_start.is_some(), turn_start)
        };

    Some(CutDecision {
        cut_index,
        is_split_turn,
        turn_start_index,
    })
}

/// Extract prior checkpoint text if `messages[0]` is a previous compaction summary.
pub fn extract_prior_checkpoint(messages: &[ChatMessage]) -> Option<&str> {
    let first = messages.first()?;
    let text = first.content.as_text()?;
    text.strip_prefix(COMPACTION_MARKER_PREFIX).map(str::trim)
}

const CHECKPOINT_SCHEMA_INSTRUCTIONS: &str = "\
Summarize the conversation so far into a concise, factual working checkpoint using these exact headings:\n\
\n\
## Objective\n\
The user's goal and desired outcome.\n\
\n\
## Requirements\n\
Explicit constraints, preferences, and acceptance criteria.\n\
\n\
## Decisions\n\
Key technical or design decisions already made.\n\
\n\
## Work State\n\
- Completed: finished actions and verified results\n\
- Active: work currently in progress\n\
- Blocked: unresolved errors or open questions\n\
\n\
## Next Move\n\
The immediate next action required.\n\
\n\
## Relevant Files\n\
Exact file paths, symbols, commands, or URLs referenced.\n\
\n\
## Important Context\n\
Critical facts, values, IDs, or tool outputs needed to continue without re-reading earlier turns.\n\
\n\
Do not call any tools. Reply with ONLY the markdown checkpoint.";

fn compaction_user_prompt(has_prior_checkpoint: bool, is_split_turn: bool) -> String {
    let mut prompt = String::new();
    if has_prior_checkpoint {
        prompt.push_str(
            "An earlier compacted summary already appears at the start of this conversation. \
             Update and merge it with the new turns below, preserving still-relevant context \
             and replacing outdated state.\n\n",
        );
    }
    if is_split_turn {
        prompt.push_str(
            "Note: the current user turn is still in progress after this cut point. Preserve \
             the user's original request and every intermediate tool finding needed to finish it.\n\n",
        );
    }
    prompt.push_str(CHECKPOINT_SCHEMA_INSTRUCTIONS);
    prompt
}

/// Primary compaction request builder: sends the unchanged live message prefix
/// plus one summarization user prompt so providers with prompt caching reuse
/// the warm cached prefix.
#[allow(clippy::too_many_arguments)]
pub fn build_live_prefix_compaction_request(
    model: &str,
    system: Option<&str>,
    tools: &[ToolSchema],
    prefix_messages: &[ChatMessage],
    is_split_turn: bool,
    timeout_ms: Option<u64>,
    num_ctx: Option<u32>,
    prompt_cache: PromptCacheMode,
    prompt_cache_key: Option<String>,
    keep_alive: Option<serde_json::Value>,
) -> ChatRequest {
    let has_prior = extract_prior_checkpoint(prefix_messages).is_some();
    let mut messages = prefix_messages.to_vec();
    messages.push(ChatMessage::new(
        "user",
        compaction_user_prompt(has_prior, is_split_turn),
    ));

    let mut req = ChatRequest::new(model.to_string(), messages);
    req.system = system.map(str::to_string);
    req.tools = tools.to_vec();
    req.max_tokens = Some(4_096);
    req.timeout_ms = timeout_ms;
    req.num_ctx = num_ctx;
    req.prompt_cache = prompt_cache;
    req.prompt_cache_key = prompt_cache_key;
    req.keep_alive = keep_alive;
    req
}

/// Detail level for flat-text transcript serialization during progressive shrink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShrinkLevel {
    /// Full message text and tool outputs.
    Full,
    /// Tool outputs clipped to 2,000 chars head+tail.
    ClipTools,
    /// Tool outputs replaced by size summaries.
    DropTools,
    /// Keep user turns and short assistant text; omit tool payloads.
    UserAndAssistantOnly,
}

impl ShrinkLevel {
    /// Choose the shrink level for attempt index `0..SHRINK_RATIOS.len()`.
    pub fn for_attempt(attempt: usize) -> Self {
        match attempt {
            0 => Self::Full,
            1 => Self::ClipTools,
            2 => Self::DropTools,
            _ => Self::UserAndAssistantOnly,
        }
    }
}

fn format_flat_entry(msg: &ChatMessage, level: ShrinkLevel) -> Option<String> {
    let text = msg.content.to_text();
    if !msg.tool_calls.is_empty() {
        let calls: Vec<String> = msg
            .tool_calls
            .iter()
            .map(|tc| match level {
                ShrinkLevel::Full => {
                    let args = serde_json::to_string(&tc.arguments).unwrap_or_default();
                    format!("{}({})", tc.name, args)
                }
                ShrinkLevel::ClipTools => {
                    let args = serde_json::to_string(&tc.arguments).unwrap_or_default();
                    let clipped = truncate_tool_result(
                        &args,
                        ToolResultBounds {
                            max_bytes: Some(1_000),
                            max_lines: Some(40),
                        },
                    );
                    format!("{}({})", tc.name, clipped)
                }
                ShrinkLevel::DropTools | ShrinkLevel::UserAndAssistantOnly => {
                    format!("{}(...)", tc.name)
                }
            })
            .collect();
        let prefix = if text.is_empty() {
            String::new()
        } else {
            format!("[Assistant]: {text}\n")
        };
        return Some(format!(
            "{prefix}[Assistant tool calls]: {}",
            calls.join(", ")
        ));
    }

    if msg.role == "tool" {
        let name = msg.tool_name.as_deref().unwrap_or("tool");
        return match level {
            ShrinkLevel::Full => Some(format!("[Tool result ({name})]: {text}")),
            ShrinkLevel::ClipTools => {
                let clipped = truncate_tool_result(
                    &text,
                    ToolResultBounds {
                        max_bytes: Some(2_000),
                        max_lines: Some(80),
                    },
                );
                Some(format!("[Tool result ({name})]: {clipped}"))
            }
            ShrinkLevel::DropTools => Some(format!(
                "[Tool result ({name}): {} bytes omitted]",
                text.len()
            )),
            ShrinkLevel::UserAndAssistantOnly => None,
        };
    }

    let label = match msg.role.as_str() {
        "user" => "User",
        "assistant" => "Assistant",
        "system" => "System",
        other => other,
    };
    if text.is_empty() {
        None
    } else {
        Some(format!("[{label}]: {text}"))
    }
}

/// Serialize `messages` into a flat text transcript bounded by `max_chars`.
/// Preserves the opening entry (`entries[0]`, the original user goal or prior
/// checkpoint) and the newest entry (`entries[last]`), dropping middle entries
/// oldest-first when the transcript exceeds `max_chars`.
pub fn serialize_flat_transcript(
    messages: &[ChatMessage],
    level: ShrinkLevel,
    max_chars: usize,
) -> String {
    let entries: Vec<String> = messages
        .iter()
        .filter_map(|m| format_flat_entry(m, level))
        .collect();
    if entries.is_empty() {
        return String::new();
    }
    if entries.len() == 1 {
        let only = &entries[0];
        if only.len() <= max_chars {
            return only.clone();
        }
        return truncate_tool_result(
            only,
            ToolResultBounds {
                max_bytes: Some(max_chars.max(256)),
                max_lines: None,
            },
        );
    }

    // Reserve budget for the opening entry (user goal or prior checkpoint) so a
    // single oversized tool result at the tail can never erase the user's task.
    let first_cap = (max_chars / 4).max(64.min(max_chars));
    let first_entry = if entries[0].len() <= first_cap {
        entries[0].clone()
    } else {
        truncate_tool_result(
            &entries[0],
            ToolResultBounds {
                max_bytes: Some(first_cap),
                max_lines: None,
            },
        )
    };
    let tail_budget = max_chars
        .saturating_sub(first_entry.len().saturating_add(2))
        .max(64);

    let tail = &entries[1..];
    let mut kept_rev: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut dropped = 0usize;

    for (idx, entry) in tail.iter().enumerate().rev() {
        let is_newest = idx == tail.len() - 1;
        let sep = if kept_rev.is_empty() { 0 } else { 2 };
        if used + sep + entry.len() <= tail_budget {
            used += sep + entry.len();
            kept_rev.push(entry.clone());
        } else if is_newest {
            // Never drop the newest entry: bound it to fit `tail_budget`.
            let clipped = truncate_tool_result(
                entry,
                ToolResultBounds {
                    max_bytes: Some(tail_budget),
                    max_lines: None,
                },
            );
            used += clipped.len();
            kept_rev.push(clipped);
        } else {
            dropped += 1;
        }
    }

    kept_rev.reverse();
    let tail_text = kept_rev.join("\n\n");
    if dropped > 0 {
        format!(
            "{first_entry}\n\n[... {dropped} earlier entries omitted to fit compaction budget ...]\n\n{tail_text}"
        )
    } else {
        format!("{first_entry}\n\n{tail_text}")
    }
}

/// Fallback compaction request builder: renders the prefix as one flat-text user
/// message with no tool schemas, sized to `ratio * input_window` (converting tokens
/// conservatively at ~3 chars/token so the summary call stays comfortably inside the
/// window). Disables prompt-cache writes because the rewritten transcript is one-off.
#[allow(clippy::too_many_arguments)]
pub fn build_flat_compaction_request(
    model: &str,
    prefix_messages: &[ChatMessage],
    is_split_turn: bool,
    attempt: usize,
    input_window: Option<u32>,
    timeout_ms: Option<u64>,
    num_ctx: Option<u32>,
    keep_alive: Option<serde_json::Value>,
) -> ChatRequest {
    let ratio = SHRINK_RATIOS
        .get(attempt)
        .copied()
        .unwrap_or(*SHRINK_RATIOS.last().unwrap_or(&0.35));
    let level = ShrinkLevel::for_attempt(attempt);
    // Reserve room for instructions + 4K output tokens; convert remaining budget at 3 chars/token.
    let window_tokens = input_window.unwrap_or(128_000);
    let usable_tokens = window_tokens.saturating_sub(6_000).max(1_024);
    let max_chars = ((usable_tokens as f64) * ratio * 3.0).max(1_024.0) as usize;

    let has_prior = extract_prior_checkpoint(prefix_messages).is_some();
    let transcript = serialize_flat_transcript(prefix_messages, level, max_chars);
    let instructions = compaction_user_prompt(has_prior, is_split_turn);

    let prompt =
        format!("{instructions}\n\n---\nConversation transcript to summarize:\n\n{transcript}");
    let mut req = ChatRequest::new(model.to_string(), vec![ChatMessage::new("user", prompt)]);
    req.system = Some(
        "You are a precise conversation compactor. Summarize the provided transcript into the \
         requested markdown checkpoint without losing exact file paths, errors, or decisions."
            .to_string(),
    );
    req.max_tokens = Some(4_096);
    req.timeout_ms = timeout_ms;
    req.num_ctx = num_ctx;
    req.prompt_cache = PromptCacheMode::Off;
    req.keep_alive = keep_alive;
    req
}

/// Replace `messages[..cut.cut_index]` with the compacted checkpoint while keeping
/// `messages[cut.cut_index..]` intact and preserving strict `user -> assistant`
/// alternation for providers that forbid consecutive `user` turns.
pub fn apply_compaction(
    messages: &[ChatMessage],
    cut: &CutDecision,
    summary: &str,
) -> Vec<ChatMessage> {
    let summary_text = if cut.cut_index >= messages.len() {
        format!(
            "{COMPACTION_MARKER_PREFIX}\n\n{}\n\nContinue the task above based on this checkpoint.",
            summary.trim()
        )
    } else {
        format!("{COMPACTION_MARKER_PREFIX}\n\n{}", summary.trim())
    };
    let mut out = Vec::with_capacity(messages.len().saturating_sub(cut.cut_index) + 2);
    out.push(ChatMessage::new("user", summary_text));
    if let Some(next) = messages.get(cut.cut_index) {
        if next.role == "user" {
            out.push(ChatMessage::new("assistant", COMPACTION_ACK_TEXT));
        }
    }
    out.extend_from_slice(&messages[cut.cut_index..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    fn tc(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({"x": 1}),
            thought_signature: None,
            arguments_truncated: false,
        }
    }

    #[test]
    fn truncate_tool_result_leaves_small_input_unchanged() {
        let s = "hello\nworld";
        assert_eq!(truncate_tool_result(s, ToolResultBounds::default()), s);
    }

    #[test]
    fn truncate_tool_result_head_and_tail_by_lines() {
        let lines: Vec<String> = (1..=100).map(|i| format!("line-{i:03}")).collect();
        let input = lines.join("\n");
        let out = truncate_tool_result(
            &input,
            ToolResultBounds {
                max_bytes: None,
                max_lines: Some(10),
            },
        );
        assert!(out.starts_with("line-001\n"));
        assert!(out.contains("line-005"));
        assert!(!out.contains("line-050"));
        assert!(out.contains("line-096"));
        assert!(out.ends_with("line-100"));
        assert!(out.contains("[... truncated "));
        assert!(out.contains("100 lines total"));
    }

    #[test]
    fn truncate_tool_result_is_utf8_safe_on_multibyte_single_line() {
        // Multi-byte UTF-8 emojis repeated with no newlines.
        let input = "🦀".repeat(2_000); // 8,000 bytes
        let out = truncate_tool_result(
            &input,
            ToolResultBounds {
                max_bytes: Some(512),
                max_lines: None,
            },
        );
        assert!(out.starts_with("🦀"));
        assert!(out.ends_with("🦀"));
        assert!(out.contains("[... truncated "));
        assert!(out.len() < input.len());
    }

    #[test]
    fn truncate_tool_result_respects_unlimited_bounds() {
        let input = "x".repeat(100_000);
        let out = truncate_tool_result(
            &input,
            ToolResultBounds {
                max_bytes: None,
                max_lines: None,
            },
        );
        assert_eq!(out.len(), 100_000);
    }

    #[test]
    fn total_input_tokens_distinguishes_anthropic_additive_vs_openai_inclusive() {
        let usage = Usage {
            prompt_tokens: 1_000,
            completion_tokens: 200,
            model: "claude-sonnet-4-6".into(),
            cache_read_input_tokens: 5_000,
            cache_creation_input_tokens: 2_000,
        };
        assert_eq!(total_input_tokens("anthropic", &usage), 8_000);
        assert_eq!(total_input_tokens("openai", &usage), 1_000);
        assert_eq!(total_input_tokens("gemini", &usage), 1_000);
    }

    #[test]
    fn hybrid_context_tracker_anchors_on_usage_and_adds_trailing_delta() {
        let mut tracker = ContextTracker::default();
        let mut msgs = vec![ChatMessage::new("user", "hello")];
        let est0 = tracker.estimate_context_tokens(Some("sys"), &[], &msgs);
        assert!(est0 > 0);

        // Provider reports exact 10,000 input tokens for msgs[..1].
        let usage = Usage {
            prompt_tokens: 10_000,
            completion_tokens: 500,
            model: "gpt-5.4-mini".into(),
            ..Default::default()
        };
        tracker.record_usage("openai", &usage, msgs.len());
        assert_eq!(
            tracker.estimate_context_tokens(Some("sys"), &[], &msgs),
            10_000
        );

        // Append 4,000 chars of trailing messages -> ~1,150+ conservative delta tokens.
        msgs.push(ChatMessage::new("assistant", "a".repeat(4_000)));
        let est1 = tracker.estimate_context_tokens(Some("sys"), &[], &msgs);
        assert!(est1 > 11_000 && est1 < 12_000, "got {est1}");

        // Reset after compaction drops the stale anchor.
        tracker.reset();
        let est_reset = tracker.estimate_context_tokens(Some("sys"), &[], &msgs);
        assert!(est_reset < 2_000, "got {est_reset}");
    }

    #[test]
    fn overflow_classifier_matches_all_providers_and_ignores_unrelated_errors() {
        for err in [
            "API error: 400 - prompt is too long: 215000 tokens > 200000 maximum",
            "API error: 400 - This model's maximum context length is 128000 tokens.",
            "API error: 400 - context_length_exceeded",
            "API error: 400 - The input token count (1050000) exceeds the maximum number of tokens allowed",
            "API error: 400 - Please reduce the length of the messages.",
            "API error: 413 - Request too large for model llama-3.3-70b",
            "API error: 400 - Input is too long for requested model.",
        ] {
            assert!(is_context_overflow_error(err), "must match: {err}");
        }
        for err in [
            "API error: 401 - invalid api key",
            "API error: 400 - Unsupported parameter: 'temperature' is not supported",
            "Rate limited: retry after 5000ms",
            "HTTP error: connection reset by peer",
        ] {
            assert!(!is_context_overflow_error(err), "must NOT match: {err}");
        }
    }

    #[test]
    fn find_cut_point_never_splits_tool_call_and_tool_result_pairs() {
        let msgs = vec![
            ChatMessage::new("user", "u1 ".repeat(100)),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c1", "read"), tc("c2", "read")]),
            ChatMessage::tool_result("c1", "read", "r1 ".repeat(200)),
            ChatMessage::tool_result("c2", "read", "r2 ".repeat(200)),
            ChatMessage::new("assistant", "done 1"),
            ChatMessage::new("user", "u2"),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c3", "write")]),
            ChatMessage::tool_result("c3", "write", "ok"),
        ];

        for keep in [10, 50, 150, 300, 1000] {
            if let Some(cut) = find_cut_point(&msgs, keep, true) {
                assert!(cut.cut_index > 0 && cut.cut_index < msgs.len());
                assert_ne!(
                    msgs[cut.cut_index].role, "tool",
                    "cut_index {} landed on a tool_result for keep={keep}",
                    cut.cut_index
                );
                // Verify every kept tool_result has its matching assistant tool_call in kept slice.
                let kept = &msgs[cut.cut_index..];
                for m in kept {
                    if m.role == "tool" {
                        let id = m.tool_call_id.as_deref().unwrap();
                        assert!(
                            kept.iter()
                                .any(|a| a.tool_calls.iter().any(|tc| tc.id == id)),
                            "orphaned tool_result {id} in kept slice (cut_index={})",
                            cut.cut_index
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn find_cut_point_supports_split_turn_inside_single_long_user_turn() {
        let msgs = vec![
            ChatMessage::new("user", "do a big refactor"),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c1", "read")]),
            ChatMessage::tool_result("c1", "read", "x".repeat(4_000)),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c2", "edit")]),
            ChatMessage::tool_result("c2", "edit", "y".repeat(4_000)),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c3", "test")]),
            ChatMessage::tool_result("c3", "test", "pass"),
        ];
        let cut = find_cut_point(&msgs, 200, false).expect("split-turn cut");
        assert!(cut.is_split_turn);
        assert_eq!(cut.turn_start_index, Some(0));
        assert_eq!(msgs[cut.cut_index].role, "assistant");
    }

    #[test]
    fn apply_compaction_maintains_role_alternation() {
        let msgs = vec![
            ChatMessage::new("user", "old question"),
            ChatMessage::new("assistant", "old answer"),
            ChatMessage::new("user", "recent question"),
            ChatMessage::new("assistant", "recent answer"),
        ];
        let cut = CutDecision {
            cut_index: 2,
            is_split_turn: false,
            turn_start_index: None,
        };
        let compacted = apply_compaction(&msgs, &cut, "## Objective\nTest");
        assert_eq!(compacted[0].role, "user");
        assert!(compacted[0]
            .content
            .to_text()
            .starts_with(COMPACTION_MARKER_PREFIX));
        assert_eq!(compacted[1].role, "assistant");
        assert_eq!(compacted[2].role, "user");
        assert_eq!(compacted[2].content.to_text(), "recent question");
        assert_eq!(compacted[3].role, "assistant");
    }

    #[test]
    fn flat_transcript_shrinks_progressively_and_never_drops_newest() {
        let msgs = vec![
            ChatMessage::new("user", "first task ".repeat(50)),
            ChatMessage::tool_result("c1", "read", "huge ".repeat(1_000)),
            ChatMessage::new("user", "newest critical task"),
        ];
        let dropped_tools = serialize_flat_transcript(&msgs, ShrinkLevel::DropTools, 10_000);
        assert!(dropped_tools.contains("bytes omitted"));
        assert!(dropped_tools.contains("newest critical task"));

        let tight = serialize_flat_transcript(&msgs, ShrinkLevel::Full, 300);
        assert!(tight.contains("newest critical task"));
        assert!(tight.contains("earlier entries omitted"));

        // A giant newest tool result must NOT erase the opening user request.
        let giant_tail = vec![
            ChatMessage::new("user", "Quote the exact END_AUDIT_MARKER from the bundle."),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c1", "read-bundle")]),
            ChatMessage::tool_result(
                "c1",
                "read-bundle",
                format!("{} END_AUDIT_MARKER=OK_9942", "x".repeat(50_000)),
            ),
        ];
        let bounded = serialize_flat_transcript(&giant_tail, ShrinkLevel::Full, 4_000);
        assert!(
            bounded.contains("Quote the exact END_AUDIT_MARKER"),
            "opening user goal must survive giant newest tool result"
        );
        assert!(
            bounded.contains("END_AUDIT_MARKER=OK_9942"),
            "tail of newest tool result must survive head+tail clipping"
        );
    }

    #[test]
    fn fit_output_tokens_clamps_to_remaining_window_with_floor() {
        // Plenty of room -> unchanged.
        assert_eq!(
            fit_output_tokens(Some(16_384), 50_000, Some(200_000)),
            Some(16_384)
        );
        // Tight room -> clamped with 1% headroom.
        assert_eq!(
            fit_output_tokens(Some(16_384), 190_000, Some(200_000)),
            Some(8_000)
        );
        // Nearly full -> floored at 1,024.
        assert_eq!(
            fit_output_tokens(Some(16_384), 199_500, Some(200_000)),
            Some(1_024)
        );
        // Small explicit request below floor stays as requested.
        assert_eq!(
            fit_output_tokens(Some(512), 199_500, Some(200_000)),
            Some(512)
        );
        // Unset stays None.
        assert_eq!(fit_output_tokens(None, 199_500, Some(200_000)), None);
    }

    #[test]
    fn find_cut_point_skips_prior_checkpoint_noop_cut() {
        // After an earlier compaction, messages[0] is already a checkpoint.
        // Cutting at index 1 would re-summarize only the checkpoint (7 -> 7 no-op).
        // Must advance past index 1 to index 4 so earlier tool turns are absorbed.
        let msgs = vec![
            ChatMessage::new(
                "user",
                format!("{COMPACTION_MARKER_PREFIX}\n\n## Objective\nAudit"),
            ),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c5", "read"), tc("c6", "read")]),
            ChatMessage::tool_result("c5", "read", "a".repeat(30_000)),
            ChatMessage::tool_result("c6", "read", "b".repeat(40_000)),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c7", "read"), tc("c8", "read")]),
            ChatMessage::tool_result("c7", "read", "c".repeat(4_000)),
            ChatMessage::tool_result("c8", "read", "d".repeat(12_000)),
        ];
        let cut = find_cut_point(&msgs, 8_000, false).expect("valid cut past prior checkpoint");
        assert_eq!(cut.cut_index, 4, "must skip no-op cut at index 1");
        let compacted = apply_compaction(&msgs, &cut, "## Objective\nUpdated");
        assert_eq!(compacted.len(), 4);
        assert_eq!(compacted[1].role, "assistant");
    }

    #[test]
    fn find_cut_point_escalates_to_full_history_when_newest_turn_dominates() {
        // A single oversized tool turn (140 KB) after a tiny user prompt cannot be
        // shrunk by cutting at index 1; compaction must summarize the full history.
        let msgs = vec![
            ChatMessage::new("user", "analyze bundle"),
            ChatMessage::assistant_with_tool_calls("", vec![tc("c1", "read-bundle")]),
            ChatMessage::tool_result("c1", "read-bundle", "x".repeat(140_000)),
        ];
        let cut = find_cut_point(&msgs, 4_000, true).expect("full-history cut");
        assert_eq!(cut.cut_index, msgs.len());
        let compacted = apply_compaction(&msgs, &cut, "## Objective\nAnalyzed bundle");
        assert_eq!(compacted.len(), 1);
        assert_eq!(compacted[0].role, "user");
        assert!(compacted[0]
            .content
            .to_text()
            .contains("Continue the task above based on this checkpoint."));

        // Single giant user message also compacts when forced on overflow.
        let giant_user = vec![ChatMessage::new("user", "y".repeat(200_000))];
        let cut_single = find_cut_point(&giant_user, 4_000, true).expect("single-message cut");
        assert_eq!(cut_single.cut_index, 1);
        assert!(find_cut_point(&giant_user, 4_000, false).is_none());
    }

    #[test]
    fn compaction_request_builders_apply_prompt_cache_policy() {
        let msgs = vec![
            ChatMessage::new("user", "task"),
            ChatMessage::new("assistant", "done"),
        ];
        let live = build_live_prefix_compaction_request(
            "claude-sonnet-4-6",
            Some("sys"),
            &[],
            &msgs,
            false,
            None,
            None,
            PromptCacheMode::On { ttl: None },
            Some("conv-123".into()),
            Some(serde_json::json!("30m")),
        );
        assert_eq!(live.prompt_cache, PromptCacheMode::On { ttl: None });
        assert_eq!(live.prompt_cache_key.as_deref(), Some("conv-123"));
        assert_eq!(live.keep_alive, Some(serde_json::json!("30m")));

        let flat = build_flat_compaction_request(
            "claude-sonnet-4-6",
            &msgs,
            false,
            0,
            Some(200_000),
            None,
            None,
            Some(serde_json::json!("30m")),
        );
        assert_eq!(flat.prompt_cache, PromptCacheMode::Off);
        assert_eq!(flat.prompt_cache_key, None);
        assert_eq!(flat.keep_alive, Some(serde_json::json!("30m")));
    }
}
