#[cfg(test)]
mod tests {
    use crate::session_engine::compact_session::acp::*;
    use crate::session_engine::compact_session::context_store::ContextSideStore;

    // The positional parser, the positional `annotate` and their tests went
    // with the positional `compress` path: the call's `content` string is read
    // by `tools::compress::content` now (its own failure list and tests live
    // there), and the `<acp>` tags are built from the served rows' persisted
    // refs by `session_engine::messages`, not from a per-request position.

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
