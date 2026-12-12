#[cfg(test)]
mod tests {
    use crate::session_engine::compact_session::acp::*;
    use crate::session_engine::compact_session::context_store::ContextSideStore;

    // ---- parse_compress_content (failure list) ----
    // A header with no body yields an empty summary (not a dropped block).
    // A single-ref header is a one-message range.
    // An en-dash separator parses like a hyphen.
    // A topic after the range is captured.
    // Multiple blocks split on each header.
    // Leading lines before the first header are ignored.
    // A malformed header line (no mNNNNN) is body, not a header.
    // Empty input yields no blocks.

    #[test]
    fn empty_input_yields_no_blocks() {
        assert_eq!(parse_compress_content("").len(), 0);
        assert_eq!(parse_compress_content("   \n  \n").len(), 0);
    }

    #[test]
    fn single_block_with_summary() {
        let blocks = parse_compress_content("m00001-m00003 a topic\nline one\nline two");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].start, 1);
        assert_eq!(blocks[0].end, 3);
        assert_eq!(blocks[0].topic.as_deref(), Some("a topic"));
        assert_eq!(blocks[0].summary, "line one\nline two");
    }

    #[test]
    fn header_without_body_keeps_empty_summary() {
        let blocks = parse_compress_content("m00010-m00012");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].summary, "");
    }

    #[test]
    fn single_ref_is_one_message_range() {
        let blocks = parse_compress_content("m00007 just this one\nbody");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].start, 7);
        assert_eq!(blocks[0].end, 7);
        assert_eq!(blocks[0].topic.as_deref(), Some("just this one"));
        assert_eq!(blocks[0].summary, "body");
    }

    #[test]
    fn en_dash_separator_parses() {
        let blocks = parse_compress_content("m00001\u{2013}m00004 topic\nsummary");
        assert_eq!(blocks.len(), 1);
        assert_eq!((blocks[0].start, blocks[0].end), (1, 4));
    }

    #[test]
    fn multiple_blocks_split_on_each_header() {
        let content = "m00001-m00002 first\na\nm00005-m00006 second\nb";
        let blocks = parse_compress_content(content);
        assert_eq!(blocks.len(), 2);
        assert_eq!((blocks[0].start, blocks[0].end), (1, 2));
        assert_eq!(blocks[0].summary, "a");
        assert_eq!((blocks[1].start, blocks[1].end), (5, 6));
        assert_eq!(blocks[1].summary, "b");
    }

    #[test]
    fn leading_lines_before_first_header_are_ignored() {
        let blocks = parse_compress_content("stray preamble\nm00001-m00002 x\nbody");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].summary, "body");
    }

    // BUG4 failure list: a summary that quotes a message ref must NOT split a
    // block. A ref glued to a token (m00132:) or embedded mid-line ((m00132))
    // is body, not a header; only a standalone mNNNNN at line start is a header.
    #[test]
    fn summary_with_internal_ref_does_not_split() {
        let content = "m00001-m00002 first\nUser said (m00132): \"do X\"\nm00132: a glued ref line\nstill body";
        let blocks = parse_compress_content(content);
        assert_eq!(blocks.len(), 1, "no false split: {blocks:?}");
        assert_eq!((blocks[0].start, blocks[0].end), (1, 2));
        assert!(blocks[0].summary.contains("(m00132)"), "{blocks:?}");
        assert!(
            blocks[0].summary.contains("m00132: a glued ref line"),
            "{blocks:?}"
        );
    }

    #[test]
    fn malformed_line_is_body_not_header() {
        let blocks = parse_compress_content("m00001-m00002 x\nnot a ref line\nmore");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].summary, "not a ref line\nmore");
    }

    // ---- ref_index (failure list) ----
    // m00001 -> 1; missing m -> None; non-digits -> None; empty -> None.

    #[test]
    fn ref_index_parses_and_rejects() {
        assert_eq!(ref_index("m00001"), Some(1));
        assert_eq!(ref_index("m12345"), Some(12345));
        assert_eq!(ref_index("12345"), None);
        assert_eq!(ref_index("m"), None);
        assert_eq!(ref_index("mabc"), None);
        assert_eq!(ref_index(""), None);
    }

    // ---- acp_tag format ----
    #[test]
    fn acp_tag_is_well_formed() {
        assert_eq!(
            acp_tag(175, 2100, "tool:bash"),
            "<acp tokens=\"2100\" type=\"tool:bash\">m00175</acp>"
        );
        assert_eq!(
            acp_tag(1, 0, "user"),
            "<acp tokens=\"0\" type=\"user\">m00001</acp>"
        );
    }

    // ---- acp_search / acp_decompress (failure list) ----
    // search: a stored block is found by keyword; limit caps the hits; an empty
    // query matches nothing; a missing keyword reports no match.
    // decompress: restores the stored content; toFile writes it to disk; an
    // unknown blockId reports not-found; an empty blockId is rejected.

    fn test_runtime(tmp: &tempfile::TempDir) -> AcpRuntime {
        let session = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::session::manager::SessionManager::in_memory(tmp.path()),
        ));
        let store = ContextSideStore::under_session(tmp.path());
        AcpRuntime::new(session, store, 100_000, 8_000)
    }

    #[test]
    fn search_finds_a_stored_block_by_keyword() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = test_runtime(&tmp);
        rt.store
            .compress("b1", "the quick brown fox jumped")
            .unwrap();
        rt.store.compress("b2", "a lazy dog slept").unwrap();
        let out = acp_search(&rt, "brown", None);
        assert!(out.contains("b1"), "{out}");
        assert!(out.contains("quick brown fox"), "{out}");
        assert!(!out.contains("b2"), "only the matching block: {out}");
    }

    #[test]
    fn search_respects_limit_and_empty_query() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = test_runtime(&tmp);
        rt.store.compress("b1", "shared token one").unwrap();
        rt.store.compress("b2", "shared token two").unwrap();
        rt.store.compress("b3", "shared token three").unwrap();
        let limited = acp_search(&rt, "shared", Some(1));
        assert!(limited.contains("showing 1"), "{limited}");
        assert!(limited.contains("2 more"), "{limited}");
        // Empty query matches nothing (it would otherwise return the whole store).
        assert!(acp_search(&rt, "   ", None).contains("empty query"));
        // A keyword no block carries reports no match.
        assert!(acp_search(&rt, "absent", None).contains("no stored block"));
    }

    #[tokio::test]
    async fn decompress_restores_stored_content() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = test_runtime(&tmp);
        rt.store.compress("b5", "exact original bytes").unwrap();
        let out = acp_decompress(&rt, "b5", None, false).await.unwrap();
        assert_eq!(out, "exact original bytes");
    }

    #[tokio::test]
    async fn decompress_to_file_writes_without_inflating_context() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = test_runtime(&tmp);
        rt.store.compress("b5", "file body here").unwrap();
        let target = tmp.path().join("restored.txt");
        let target_str = target.to_str().unwrap();
        let out = acp_decompress(&rt, "b5", Some(target_str), true)
            .await
            .unwrap();
        assert!(out.contains("written to"), "{out}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "file body here");
    }

    #[tokio::test]
    async fn decompress_unknown_block_and_empty_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rt = test_runtime(&tmp);
        let missing = acp_decompress(&rt, "b99", None, false).await.unwrap();
        assert!(missing.contains("no block stored"), "{missing}");
        assert!(acp_decompress(&rt, "  ", None, false).await.is_err());
    }
}
