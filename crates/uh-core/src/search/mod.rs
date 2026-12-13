//! Keyword search over the compressed history: block summaries and the
//! folded-away originals.
//!
//! Design from billion-context (MIT, <https://github.com/ranxianglei/billion-context>
//! @935d3ae) `kernel/src/search/`; no code is ported. `semantic.ts` is absent:
//! it needs embeddings, which this build has no model for.
//!
//! Six modules, one call: [`types`] (the docs, the hits, the options),
//! [`tokenizer`] + [`stemmer`] (terms), [`doc_cache`] (each doc's features,
//! computed once), [`algorithms`] (substring / BM25 / fuzzy / hybrid), and
//! [`index`] (role weights, floor, total order, limit). The caller builds the
//! docs from its own session; nothing here reads a journal.
//!
//! `search_context` itself asks for [`Algorithm::Substring`] with
//! `min_score = 1e-9`, exactly like the reference proxy
//! (`src/decompress-shared.ts:869`): the hybrid default's fuzzy n-gram channel
//! turns a garbage query into weak matches, which would regress the #2751
//! no-match answer. The other three strategies stay available to any surface
//! that wants ranking rather than lookup.
//!
//! # Failure list (written BEFORE the code; one test per line in `tests.rs`)
//!
//! Terms and OR:
//! 1.  a multi-word query whose words sit in different places still finds the
//!     doc (per-term OR, not one literal phrase) — the bug this module fixes;
//! 2.  a term repeated three times ranks above the same term once;
//! 3.  a query with no term at all (`"   "`) matches nothing;
//! 4.  an empty corpus answers empty, never panics.
//!
//! Ranking:
//! 5.  equal scores keep insertion order (the answer is deterministic);
//! 6.  BM25 gives a term present in every doc a near-zero IDF, so it cannot
//!     outrank a discriminating term;
//! 7.  BM25 normalizes by length: the shorter doc wins at equal frequency;
//! 8.  fuzzy rescues a typo the substring channel misses;
//! 9.  fuzzy's gate admits a two-character CJK token but not a two-character
//!     Latin one;
//! 10. hybrid ranks the exact lexical match first on a mixed corpus.
//!
//! Round trip:
//! 11. a message hit names the block that folded it;
//! 12. a block hit names itself;
//! 13. `min_score` drops a zero-score doc while `1e-9` keeps a one-occurrence
//!     hit;
//! 14. `limit` cuts the list and the caller can count the remainder;
//! 15. role weight orders a user message above a tool row at equal lexical
//!     evidence;
//! 16. a CJK query matches by bigram (no dictionary in this build).

mod algorithms;
mod doc_cache;
mod index;
mod stemmer;
mod tokenizer;
mod types;

pub use index::{preview, search_hits};
pub use types::{Algorithm, DocKind, DocRole, Hit, Options, SearchDoc};

#[cfg(test)]
mod tests;
