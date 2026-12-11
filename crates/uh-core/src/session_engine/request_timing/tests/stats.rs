use super::*;

/// The session averages: how each record kind can be lost or miscounted
/// (no sample yet, a missing phase, a zero-token reply, a non-finite
/// phase) and how the means weigh (TTFT per request, throughput over
/// the summed generation spans).
#[test]
fn the_averages_follow_the_recorded_samples() {
    let stats = RequestTimingStats::new();
    assert_eq!(
        stats.snapshot(),
        RequestTimingAverages {
            avg_ttft_ms: None,
            avg_tokens_per_sec: None,
        },
        "no completed request, no average"
    );

    stats.record(Some(400.0), Some(1000.0), 50);
    let one = stats.snapshot();
    assert_eq!(one.avg_ttft_ms, Some(400.0));
    assert_eq!(one.avg_tokens_per_sec, Some(50.0), "50 tok in 1 s");

    // A second, longer and slower reply: the TTFT mean is per request,
    // the throughput weighs by duration (110 tok over 4 s, not the mean
    // of 50 and 20).
    stats.record(Some(600.0), Some(3000.0), 60);
    let two = stats.snapshot();
    assert_eq!(two.avg_ttft_ms, Some(500.0));
    assert_eq!(two.avg_tokens_per_sec, Some(27.5));

    // A reply with no first token and no output adds no sample at all;
    // a zero-token reply still counts its TTFT but not the throughput.
    stats.record(None, None, 0);
    stats.record(Some(500.0), Some(2000.0), 0);
    stats.record(Some(f64::NAN), Some(f64::INFINITY), 10);
    let after = stats.snapshot();
    assert_eq!(after.avg_ttft_ms, Some(500.0), "the 500 ms sample joined");
    assert_eq!(after.avg_tokens_per_sec, Some(27.5), "throughput unchanged");
}

/// Log off, the averages still feed: a silent timed request (options
/// untouched, no JSONL entry) lands its TTFT in the wiring's store.
#[tokio::test]
async fn silent_timing_feeds_the_averages_without_a_log_entry() {
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("agent.jsonl");
    let wiring = Arc::new(RequestTimingWiring::new(
        Arc::new(|| false),
        RequestTimingLog::at(&log_path),
    ));
    let (response_tx, response_rx) = gate();
    let (first_tx, first_rx) = gate();
    let (done_tx, done_rx) = gate();
    response_tx.send(()).unwrap();
    first_tx.send(()).unwrap();
    done_tx.send(()).unwrap();
    let provider = scripted_provider(test_model(), response_rx, first_rx, done_rx, false);
    let stream = instrument_stream_fn(Arc::clone(&wiring), provider)(
        test_model(),
        LlmContext::default(),
        StreamRequestOptions::default(),
    )
    .await
    .unwrap();
    drain(stream).await;
    assert!(timing_entries(&log_path).is_empty(), "flag-off silence");
    assert!(
        wiring.stats_handle().snapshot().avg_ttft_ms.is_some(),
        "the completed request measured its TTFT"
    );
}
