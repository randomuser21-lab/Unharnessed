//! Domain types of the search engine.
//!
//! Design from billion-context (MIT, <https://github.com/ranxianglei/billion-context>
//! @935d3ae), `kernel/src/search/types.ts`; no code is ported.
//!
//! A search runs over [`SearchDoc`]s: the compressed history as the model can
//! still reach it (block summaries) plus the folded originals. The host builds
//! the docs; the engine never reads a session.

/// Where a hit came from: a block's summary, or a folded-away original.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocKind {
    /// A compressed block: its topic + summary.
    Block,
    /// The original text of a row a block folded away.
    Message,
}

/// The role a doc carries, for role weighting (a human ask outranks a log).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocRole {
    User,
    Assistant,
    Tool,
}

/// One searchable document. `text` is what the algorithm scores; `reference`
/// is what the model is told (a block id, or an `mNNNNN` ref).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchDoc {
    pub kind: DocKind,
    pub reference: String,
    pub text: String,
    /// The block that owns this doc (its own id for a block doc, the owning
    /// block for a folded original).
    pub block_id: Option<String>,
    pub role: Option<DocRole>,
    /// The doc's size, surfaced in the hit line when known.
    pub tokens: u64,
    /// Insertion order: the tie-break that keeps an answer deterministic.
    pub order: usize,
}

/// One ranked hit.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub reference: String,
    pub score: f64,
    pub kind: DocKind,
    pub block_id: Option<String>,
    pub tokens: u64,
    /// The doc this hit came from (for the caller's labels/snippets).
    pub order: usize,
}

/// The ranking strategies the reference ships. `semantic` is absent: it needs
/// embeddings, which this build has no model for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    /// Exact lowercased substring counts, ONE COUNT PER QUERY TERM (OR).
    Substring,
    /// BM25 with stemming and CJK bigrams (`k1 = 1.2`, `b = 0.75`).
    Bm25,
    /// Character-bigram overlap: typos and cross-script recall.
    Fuzzy,
    /// `0.7 * bm25 + 0.3 * fuzzy`, each max-normalized.
    Hybrid,
}

/// Options of one call. Defaults follow the reference:
/// `DEFAULT_ALGORITHM = hybrid`, `limit 10`, `minScore 0.01`
/// (`kernel/src/search/types.ts:98-109`). The preview length is not an option
/// here: [`super::preview`] takes it as an argument, so a field the engine
/// never read would only invite the belief that it controls the snippet.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub algorithm: Algorithm,
    pub limit: usize,
    pub min_score: f64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            algorithm: Algorithm::Hybrid,
            limit: 10,
            min_score: 0.01,
        }
    }
}

/// Per-role weights applied after scoring (reference `DEFAULT_ROLE_WEIGHTS`):
/// human intent outranks machine noise at equal lexical evidence.
pub const ROLE_WEIGHT_USER: f64 = 1.5;
pub const ROLE_WEIGHT_ASSISTANT: f64 = 1.0;
pub const ROLE_WEIGHT_TOOL: f64 = 0.6;
pub const ROLE_WEIGHT_BLOCK: f64 = 1.0;

/// The weight a doc's score is multiplied by.
pub(crate) fn role_weight(doc: &SearchDoc) -> f64 {
    match doc.kind {
        DocKind::Block => ROLE_WEIGHT_BLOCK,
        DocKind::Message => match doc.role {
            Some(DocRole::User) => ROLE_WEIGHT_USER,
            Some(DocRole::Assistant) => ROLE_WEIGHT_ASSISTANT,
            // The reference's chain sends every other role to `tool`
            // (`index.ts:66-73`); an unknown role is a machine row, not an
            // assistant statement.
            _ => ROLE_WEIGHT_TOOL,
        },
    }
}
