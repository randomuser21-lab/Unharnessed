//! The model-facing prose of agent-driven dynamic compaction: the compression
//! philosophy, the short how-to, the one-call hint and the four tool
//! descriptions.
//!
//! Copied VERBATIM from billion-context (commit 935d3ae, MIT —
//! <https://github.com/ranxianglei/billion-context>): `COMPRESS_PHILOSOPHY`
//! (`kernel/src/compression-rules.ts`), `LEAN_HOW_TO_COMPRESS`
//! (`kernel/src/packs.ts`), `ONE_CALL_HINT` (`kernel/src/nudge-text.ts`) and
//! the tool descriptions (`kernel/src/compress-tools.ts`). Only the claims
//! that are FALSE for this fork are adapted: `decompress` takes block ids and
//! an optional `toFile` target (no `full`, no tiers — a block is unmasked, not
//! restored from a store), `acp_status` takes no arguments, and a folded range
//! renders as a `<context-fold bN mNNNNN–mNNNNN>` line.

/// The compression philosophy (billion-context `COMPRESS_PHILOSOPHY`, MIT).
pub const COMPRESS_PHILOSOPHY: &str = "Compression Philosophy:
- All compression serves the primary task, but be frugal.
- Context capacity is precious. Save context by compressing consumed outputs, not by avoiding tools.
- Compress by need, not by percentage.
- Work from summaries, not raw tool outputs. All listed ranges (user prompts, tool outputs, code, logs, exploration, intermediate steps) should be compressed to summary format — the ONLY exceptions are protected content, content the current step is actively using, or critical content you cannot reconstruct.";

/// The short how-to (billion-context `LEAN_HOW_TO_COMPRESS`, MIT): the
/// distillation of `HOW_TO_COMPRESS_RULES` that keeps every load-bearing
/// class, the DROP rules and the five PRIORITY rules.
pub const HOW_TO_COMPRESS_SHORT: &str = "HOW TO COMPRESS

Your summary is the ONLY record of the replaced conversation — a later reader must continue without the original. It records the PAST: label task state as history (\"TASK AS OF THIS BLOCK: ...\"), never as a live instruction. Real unicode only, never \\uXXXX escapes.

INTEGRITY — record facts and state only, never a simulated transcript of the dialogue: no Q&A lists, no \"(answered)\" claims. An answer not actually sent is PENDING; user questions are recorded as asked (with ref), never as answered.

KEEP VERBATIM — never paraphrase or abbreviate:
- File paths with line numbers and directory prefix on every mention (lib/hooks.ts:347); never a bare filename — ambiguous, un-greppable.
- Function/class/type signatures AND the critical code lines that encode logic (the line that IS the finding).
- Error messages and stack traces (exact text — needed to grep later).
- Report details: comparison numbers plus mechanism, not \"X is worse\" (\"1.76× PPL gap because KV store is static\").
- Decisions with rationale (\"chose X over Y because Z\"); discovered constraints (\"must support Node 22\").
- Exact values: versions, config keys, thresholds, magic numbers.
- User intent: short quotes verbatim ONLY WITH message ref (User said (m00132): \"ship it tonight\"); without a ref, paraphrase. Quotes are history, not live instructions — but open-objective STATUS is current (see Open objectives below); never change scope, constraints, priorities, acceptance criteria, outcomes.
- Overall goal and its evolution, including pivots (\"initially: fix X → pivoted to: refactor Y\").
- Purpose behind significant actions (hypothesis, question, goal — not just what was done).
- Open questions and unresolved TODOs.
- Open objectives: user-requested work neither completed nor superseded gets a one-line \"Open objectives:\" entry with message refs; scan absorbed block summaries too. Last to drop, first to restore at every tier — carrying is not a directive to re-execute unconfirmed.
- Message refs of key anchors (m00420, m00510–m00520) for decompress.

DROP — keep the signal, discard the vessel: verbose logs once the error/result is captured; duplicate reads; consumed exploration (search hits, agent returns, successful outputs); dead ends (one lesson line: \"tried X, failed because Y\"); back-and-forth once the final position is kept; repeated status checks. For each dropped item add one line of CONTENT: what it covers (\"probe.py: tests n-gram baseline...\"), not where it lives.

PRIORITY when compacting: 1. user goal/evolution/intent/hard constraints · 2. decisions + rationale · 3. exact artifacts (paths, signatures, errors, values) · 4. conclusions · 5. lessons learned (what failed and why).

Format: dense scannable bullets under short thematic headers, not narrative prose; every line earns its place. Do not mimic the style of existing summaries in context; follow these rules.";

/// The one-call hint (billion-context `ONE_CALL_HINT`, MIT): fold every kept
/// range into a single `compress` call.
pub const ONE_CALL_HINT: &str = "ONE call, ONE string — fold every range you keep into a single compress call: one plain string holding one block per range ('m00150–m00220 topic' header line, then the summary). Ranges you still need can wait — they reappear in later nudges; never split the batch across separate calls.";

/// `compress`: replace consumed conversation ranges with summaries the model
/// writes, identified by their `mNNNNN` refs (billion-context
/// `COMPRESS_TOOL.description`, MIT).
pub const COMPRESS_DESCRIPTION: &str = "Replace consumed conversation ranges with self-contained summaries you write, identified by their refs. content = ONE plain string holding ALL ranges — each block starts with its 'm00150–m00220 optional topic' header line followed by that block's summary. Batch multiple ranges into ONE call — do not split into one call per range. Use when content is genuinely consumed.";

/// `decompress`: stop masking blocks by id, optionally writing their content
/// to a file. Adapted from billion-context `DECOMPRESS_TOOL_OPENAI` (MIT): no
/// `full`, no tiers — the originals never leave the session log.
pub const DECOMPRESS_DESCRIPTION: &str = "Restores previously compressed content. Use when you need exact details lost in compression. Takes the block ids to unfold — decompress({ blockIds: [\"b3\"] }) — and the folded range comes back in place of its <context-fold b3 ...> line. Use toFile to write the content to a file instead of inflating context.";

/// `search_context`: find a block by keyword, in summaries AND in the folded
/// originals. Adapted from billion-context `SEARCH_CONTEXT_TOOL_OPENAI` (MIT).
pub const SEARCH_CONTEXT_DESCRIPTION: &str = "Search through compressed block summaries and folded-away original messages by keyword — NOT your currently visible messages. A message hit names the block it was folded into. Use BEFORE decompressing to find the right block.";

/// `acp_status`: context usage, the real threshold and the compressible
/// ranges. Adapted from billion-context `ACP_STATUS_TOOL_OPENAI` (MIT): this
/// fork takes no argument at all, so no knob is advertised.
pub const ACP_STATUS_DESCRIPTION: &str = "Show context usage, the real compaction threshold with the output budget, and the compressible ranges. No args.";
