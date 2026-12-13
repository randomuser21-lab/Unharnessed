//! The failure list of [`super`], one test per line.

use super::{search_hits, Algorithm, DocKind, DocRole, Options, SearchDoc};

fn doc(order: usize, reference: &str, text: &str) -> SearchDoc {
    SearchDoc {
        kind: DocKind::Block,
        reference: reference.to_string(),
        text: text.to_string(),
        block_id: Some(reference.to_string()),
        role: Some(DocRole::Assistant),
        tokens: 0,
        order,
    }
}

fn message(order: usize, reference: &str, text: &str, block: &str, role: DocRole) -> SearchDoc {
    SearchDoc {
        kind: DocKind::Message,
        reference: reference.to_string(),
        text: text.to_string(),
        block_id: Some(block.to_string()),
        role: Some(role),
        tokens: 0,
        order,
    }
}

/// What `search_context` asks for: literals, and any positive score is a hit.
fn lookup(docs: &[SearchDoc], query: &str) -> Vec<String> {
    search_hits(
        docs,
        query,
        Options {
            algorithm: Algorithm::Substring,
            limit: 10,
            min_score: 1e-9,
        },
    )
    .into_iter()
    .map(|hit| hit.reference)
    .collect()
}

// 1: the words of a multi-word query do not have to sit together.
#[test]
fn s01_per_term_or_finds_scattered_words() {
    let docs = [
        doc(0, "b1", "auth middleware rewrite"),
        doc(1, "b2", "the token lives in a cookie"),
        doc(2, "b3", "unrelated discussion of logs"),
    ];
    // No doc holds the whole phrase "auth token refresh".
    assert_eq!(lookup(&docs, "auth token refresh"), ["b1", "b2"]);
}

// 2: more occurrences outrank fewer.
#[test]
fn s02_frequency_orders_hits() {
    let docs = [doc(0, "b1", "cache"), doc(1, "b2", "cache cache cache")];
    assert_eq!(lookup(&docs, "cache"), ["b2", "b1"]);
}

// 3: a blank query matches nothing.
#[test]
fn s03_blank_query_matches_nothing() {
    let docs = [doc(0, "b1", "anything")];
    assert!(lookup(&docs, "   ").is_empty());
}

// 4: an empty corpus answers empty.
#[test]
fn s04_empty_corpus_answers_empty() {
    assert!(lookup(&[], "auth").is_empty());
}

// 5: ties keep insertion order.
#[test]
fn s05_ties_keep_insertion_order() {
    let docs = [doc(0, "b1", "same body"), doc(1, "b2", "same body")];
    assert_eq!(lookup(&docs, "body"), ["b1", "b2"]);
}

// 6: a term present in every doc carries almost no IDF.
//
// The fixture is built so ONLY the IDF can decide the order: doc `b` holds the
// universal term far more often than doc `a`, and the lengths are equal, so
// with `idf == 1` (the no-IDF implementation) `b` wins on term frequency. It
// is `a`'s discriminating term outranking `b`'s four repetitions that proves
// the IDF is applied.
#[test]
fn s06_bm25_idf_downweights_a_universal_term() {
    let docs = [
        doc(0, "a", "the unique"),
        doc(1, "b", "the the the the the"),
        doc(2, "c", "the other"),
    ];
    let hits = search_hits(
        &docs,
        "the unique",
        Options {
            algorithm: Algorithm::Bm25,
            limit: 10,
            min_score: 0.0,
        },
    );
    assert_eq!(hits[0].reference, "a", "the discriminating term wins");
    assert_eq!(hits[1].reference, "b", "{hits:?}");
}

// 7: length normalization: the shorter doc wins at equal frequency.
#[test]
fn s07_bm25_length_normalization() {
    let long = format!("target {}", "filler ".repeat(200));
    let docs = [doc(0, "long", &long), doc(1, "short", "target")];
    let hits = search_hits(
        &docs,
        "target",
        Options {
            algorithm: Algorithm::Bm25,
            limit: 10,
            min_score: 0.0,
        },
    );
    assert_eq!(hits[0].reference, "short");
}

// 8: fuzzy rescues a typo the substring channel misses.
#[test]
fn s08_fuzzy_matches_a_typo() {
    let docs = [doc(0, "b1", "authentication token refresh")];
    assert!(lookup(&docs, "authentcation").is_empty());
    let hits = search_hits(
        &docs,
        "authentcation",
        Options {
            algorithm: Algorithm::Fuzzy,
            limit: 10,
            min_score: 0.0,
        },
    );
    assert_eq!(hits[0].reference, "b1");
    assert!(hits[0].score > 0.0);
}

// 9: fuzzy's gate: two CJK characters pass, two Latin characters do not.
#[test]
fn s09_fuzzy_gate_admits_short_cjk_only() {
    let docs = [doc(0, "b1", "缓存失效")];
    let fuzzy = |query: &str| {
        search_hits(
            &docs,
            query,
            Options {
                algorithm: Algorithm::Fuzzy,
                limit: 10,
                min_score: 0.0,
            },
        )
        .first()
        .map(|hit| hit.score)
        .unwrap_or(0.0)
    };
    assert!(
        fuzzy("缓存") > 0.0,
        "a two-character CJK term is a real term"
    );
    assert_eq!(fuzzy("to"), 0.0, "a two-character Latin term is noise");
}

// 10: hybrid ranks the exact lexical match first.
#[test]
fn s10_hybrid_ranks_the_exact_match_first() {
    let docs = [
        doc(0, "noise", "compression of logs and metrics"),
        doc(1, "exact", "context compression block summary"),
        doc(2, "typo", "context compresion block"),
    ];
    let hits = search_hits(&docs, "compression block", Options::default());
    assert_eq!(hits[0].reference, "exact");
}

// 11: a message hit names the block that folded it.
#[test]
fn s11_message_hit_names_its_block() {
    let docs = [message(
        0,
        "m00012",
        "the auth token refresh",
        "b3",
        DocRole::Tool,
    )];
    let hits = search_hits(
        &docs,
        "token",
        Options {
            algorithm: Algorithm::Substring,
            limit: 5,
            min_score: 1e-9,
        },
    );
    assert_eq!(hits[0].kind, DocKind::Message);
    assert_eq!(hits[0].block_id.as_deref(), Some("b3"));
}

// 12: a block hit names itself.
#[test]
fn s12_block_hit_names_itself() {
    let docs = [doc(0, "b7", "summary of the migration")];
    let hits = search_hits(
        &docs,
        "migration",
        Options {
            algorithm: Algorithm::Substring,
            limit: 5,
            min_score: 1e-9,
        },
    );
    assert_eq!(hits[0].block_id.as_deref(), Some("b7"));
}

// 13: the floor keeps one occurrence at 1e-9 and drops it above its score.
#[test]
fn s13_min_score_is_the_floor() {
    let docs = [doc(0, "b1", "one cache mention")];
    let at = |min_score: f64| {
        search_hits(
            &docs,
            "cache",
            Options {
                algorithm: Algorithm::Substring,
                limit: 5,
                min_score,
            },
        )
        .len()
    };
    assert_eq!(at(1e-9), 1);
    // One occurrence scores exactly 1.0 (weight 1.0 for a block doc), so a
    // floor above it is what drops the doc.
    assert_eq!(at(1.5), 0);
}

// 14: the limit cuts the list.
#[test]
fn s14_limit_cuts_the_list() {
    let docs: Vec<SearchDoc> = (0..5)
        .map(|at| doc(at, &format!("b{at}"), "cache cache"))
        .collect();
    let hits = search_hits(
        &docs,
        "cache",
        Options {
            algorithm: Algorithm::Substring,
            limit: 2,
            min_score: 1e-9,
        },
    );
    assert_eq!(hits.len(), 2);
}

// 15: a user message outranks a tool row at equal lexical evidence.
#[test]
fn s15_role_weight_orders_user_over_tool() {
    let docs = [
        message(0, "m00001", "cache", "b1", DocRole::Tool),
        message(1, "m00002", "cache", "b1", DocRole::User),
    ];
    let hits = search_hits(
        &docs,
        "cache",
        Options {
            algorithm: Algorithm::Substring,
            limit: 5,
            min_score: 1e-9,
        },
    );
    assert_eq!(hits[0].reference, "m00002");
}

// 16: a CJK query matches by bigram.
//
// Through BM25, so the TOKENIZER is what is exercised: the substring channel
// would answer this with a literal `contains` and the tokenizer could be
// deleted without failing. The second half pins the other direction — a doc
// that shares no bigram must score zero, which the single-character fallback
// used to break (验/证 matching 试验证明).
#[test]
fn s16_cjk_query_matches_by_bigram() {
    let docs = [
        doc(0, "b1", "身份验证流程的说明"),
        doc(1, "b2", "试验证明缓存失效"),
    ];
    let bm25 = |query: &str| {
        search_hits(
            &docs,
            query,
            Options {
                algorithm: Algorithm::Bm25,
                limit: 10,
                min_score: 0.0,
            },
        )
        .into_iter()
        .filter(|hit| hit.score > 0.0)
        .map(|hit| hit.reference)
        .collect::<Vec<_>>()
    };
    assert_eq!(bm25("缓存失效"), ["b2"]);
    // The cross-word bigram trap, stated as a rule: 验证 is also a bigram of
    // 试验证明, so b2 may come back — but b1 holds two of the query's three
    // bigrams and must rank first. Without a CJK dictionary the boundary
    // bigram cannot be excluded, so the ORDER is the guarantee here.
    let hits = bm25("身份验证");
    assert_eq!(hits.first().map(String::as_str), Some("b1"), "{hits:?}");
}
