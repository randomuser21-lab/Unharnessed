use super::*;

/// The token/line pruning variant (`compaction.tokenPrune`): a pure,
/// LLM-free text transform that collapses low-information content in the
/// OLD messages before each request while the most recent
/// `DEFAULT_KEEP_RECENT` stay byte-identical. The E2E proof: the same
/// scripted conversation (many turns, each carrying a huge tool-output-like
/// blob) is run twice — once with pruning OFF (the default) and once with
/// `compaction.tokenPrune` on. The faux provider estimates usage from the
/// serialized context (chars/4), so the pruned run's peak `totalTokens` is
/// a fraction of the baseline's and stays under the context window.
#[test]
fn print_mode_token_prune_reduces_peak_total_tokens() {
    // The peak `totalTokens` across the assistant `message_end` rows.
    fn peak_total_tokens(stdout: &str) -> u64 {
        stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| {
                event["type"] == "message_end" && event["message"]["role"] == "assistant"
            })
            .filter_map(|event| event["message"]["usage"]["totalTokens"].as_u64())
            .max()
            .unwrap_or(0)
    }

    // A 2M window so the summarizer never fires: the only shrinker in play
    // is the pruning transform. 20 turns, each a ~20k-char blob (past the
    // 4k huge threshold, so each collapses to head+tail once it ages out
    // of the keep-recent tail). The baseline peak grows with every turn;
    // the pruned peak stays bounded by the live working set.
    let context_window = 2_000_000u64;
    let responses: Vec<serde_json::Value> = (0..20)
        .map(|i| serde_json::json!({"text": format!("reply {i}")}))
        .collect();
    let script = serde_json::json!({
        "contextWindow": context_window,
        "responses": responses,
    });
    let prompts: Vec<String> = (0..20)
        .map(|i| format!("turn {i} {}", "A".repeat(20_000)))
        .collect();
    let prompt_refs: Vec<&str> = prompts.iter().map(String::as_str).collect();

    // Baseline: pruning OFF (the default).
    let base_home = isolated_home();
    let mut base_args: Vec<&str> = vec!["--mode", "json", "-p"];
    base_args.extend(prompt_refs.iter().copied());
    let (base_out, base_err, base_code) = run_in_home(base_home.path(), &base_args, &script);
    assert_eq!(base_code, 0, "stderr: {base_err}");
    let base_peak = peak_total_tokens(&base_out);

    // Pruning ON via `compaction.tokenPrune`.
    let prune_home = isolated_home();
    write_compaction_settings(
        prune_home.path(),
        &serde_json::json!({"compaction": {"tokenPrune": true}}),
    );
    let mut prune_args: Vec<&str> = vec!["--mode", "json", "-p"];
    prune_args.extend(prompt_refs.iter().copied());
    let (prune_out, prune_err, prune_code) = run_in_home(prune_home.path(), &prune_args, &script);
    assert_eq!(prune_code, 0, "stderr: {prune_err}");
    let prune_peak = peak_total_tokens(&prune_out);

    // The pruned peak is a small fraction of the baseline and well under
    // the context window: the transform shrank the live context.
    assert!(base_peak > 0, "baseline reported usage");
    assert!(
        prune_peak * 2 < base_peak,
        "pruned peak {prune_peak} should be < 1/2 of baseline {base_peak}"
    );
    assert!(
        prune_peak < context_window,
        "pruned peak {prune_peak} stays under the context window {context_window}"
    );
}

/// The reported-overflow failure text (TS `_checkCompaction` verbatim).
const OVERFLOW_RECOVERY_FAILED: &str = "Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.";

/// The full compact-and-retry cycle (verified against the TS binary with
/// the same scripted provider): an overflow error drops the failed turn,
/// runs one compaction, re-issues the turn, and the second overflow ends
/// the run with the assistant error plus the reported failure row on
/// stderr, exit 1.
#[test]
fn print_mode_overflow_compacts_retries_once_then_reports() {
    let home = isolated_home();
    write_compaction_settings(home.path(), &compactable_settings());
    let script = serde_json::json!({
        "responses": [
            {"text": "seed reply"},
            overflow_error(0),
            {"text": "the summary"},
            overflow_error(50),
        ]
    });
    let seed = format!("seed turn {}", "x".repeat(48_000));
    let probe = format!("overflow probe {}", "x".repeat(48_000));
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", &seed, &probe], &script);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty(), "stdout: {stdout}");
    let error_at = stderr
        .find("prompt is too long: 213462 tokens > 200000 maximum")
        .expect("the overflow error surfaces");
    let reported_at = stderr
        .find(OVERFLOW_RECOVERY_FAILED)
        .expect("the reported failure row surfaces");
    assert!(
        error_at < reported_at,
        "the primary error precedes the reported outcome row: {stderr}"
    );
    // The durable surface: one compaction entry, one failed outcome row,
    // and no re-added user message for the retried turn.
    let files = session_files(home.path());
    assert_eq!(files.len(), 1);
    let entries = read_entries(&files[0]);
    let compactions = entries
        .iter()
        .filter(|entry| entry["type"] == "compaction")
        .count();
    assert_eq!(compactions, 1, "one compaction entry");
    // A custom-row file entry flattens its payload: `customType` and the
    // details sit at the top level of the JSONL line.
    let outcome = entries
        .iter()
        .find(|entry| entry["customType"] == "compaction_outcome")
        .expect("the durable outcome row");
    let outcome_content = serde_json::to_string(&outcome["content"]).unwrap();
    assert!(outcome_content.contains(OVERFLOW_RECOVERY_FAILED));
    assert_eq!(outcome["details"]["reason"], "overflow");
    assert_eq!(outcome["details"]["outcome"], "failed");
    let users = entries
        .iter()
        .filter(|entry| entry["type"] == "message" && entry["message"]["role"] == "user")
        .count();
    assert_eq!(users, 2, "the retry re-issued without re-adding the prompt");
}

/// The retry on the compacted context recovers the turn: the final answer
/// prints normally, exit 0, and the compaction entry is durable.
#[test]
fn print_mode_overflow_retry_recovers_the_turn() {
    let home = isolated_home();
    write_compaction_settings(home.path(), &compactable_settings());
    let script = serde_json::json!({
        "responses": [
            {"text": "seed reply"},
            overflow_error(0),
            {"text": "the summary"},
            {"text": "recovered reply"},
        ]
    });
    let seed = format!("seed turn {}", "x".repeat(48_000));
    let probe = format!("overflow probe {}", "x".repeat(48_000));
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", &seed, &probe], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "recovered reply\n");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    let files = session_files(home.path());
    let entries = read_entries(&files[0]);
    let compactions = entries
        .iter()
        .filter(|entry| entry["type"] == "compaction")
        .count();
    assert_eq!(compactions, 1);
    assert!(
        !entries
            .iter()
            .any(|entry| entry["customType"] == "compaction_outcome"),
        "no failure rows on a recovered retry"
    );
}

/// A skipped overflow recovery (nothing compactable) surfaces the warning
/// row on stderr and exits 0 — the TS text-mode contract where the dropped
/// error turn leaves no primary answer (verified against the TS binary).
#[test]
fn print_mode_overflow_skip_surfaces_the_warning_row() {
    let home = isolated_home();
    write_compaction_settings(
        home.path(),
        &serde_json::json!({
            "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 100_000 }
        }),
    );
    let script = serde_json::json!({ "responses": [overflow_error(0)] });
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", "overflow probe"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert!(stdout.is_empty(), "stdout: {stdout}");
    assert_eq!(
        stderr,
        "Auto-compaction skipped: Session is too short to compact — try again once it grows\n"
    );
    assert!(
        !stderr.contains("No response produced."),
        "the TS text mode stays silent without a primary: {stderr}"
    );
}

/// The json-mode event stream for the compact-and-retry cycle (verified
/// against the TS binary's session events): the `compaction_start` /
/// `compaction_end` pair with `reason: "overflow"` and `willRetry: true`,
/// the retried turn without a new user message, and the reported failure
/// surface — the outcome row's message pair, then the `compaction_end`
/// failure. json mode keeps the TS exit contract (0 unless the autonomous
/// gates or a thrown error decide otherwise).
#[test]
fn print_mode_overflow_json_streams_the_compaction_events() {
    let home = isolated_home();
    write_compaction_settings(home.path(), &compactable_settings());
    let script = serde_json::json!({
        "responses": [
            {"text": "seed reply"},
            overflow_error(0),
            {"text": "the summary"},
            overflow_error(50),
        ]
    });
    let seed = format!("seed turn {}", "x".repeat(48_000));
    let probe = format!("overflow probe {}", "x".repeat(48_000));
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &seed, &probe],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();
    // The pair before the retried turn: start, then end with willRetry.
    let start_at = events
        .iter()
        .position(|event| event["type"] == "compaction_start" && event["reason"] == "overflow")
        .expect("the compaction_start event");
    let success_at = events
        .iter()
        .position(|event| {
            event["type"] == "compaction_end"
                && event["reason"] == "overflow"
                && event["willRetry"] == true
        })
        .expect("the successful compaction_end event");
    assert!(start_at < success_at);
    assert_eq!(events[success_at]["result"]["summary"], "the summary");
    assert_eq!(events[success_at]["aborted"], false);
    // The retried turn's overflow error settles after the compaction.
    let retried_error_at = events
        .iter()
        .rposition(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["stopReason"] == "error"
        })
        .expect("the retried overflow error");
    assert!(
        success_at < retried_error_at,
        "the retried turn follows the compaction"
    );
    // No user message was re-added for the retry.
    let users = events
        .iter()
        .filter(|event| event["type"] == "message_start" && event["message"]["role"] == "user")
        .count();
    assert_eq!(users, 2);
    // The reported failure surface: the durable row's message pair, then
    // the `compaction_end` failure with the TS text and no severity.
    let row_at = events
        .iter()
        .position(|event| {
            event["type"] == "message_end"
                && event["message"]["customType"] == "compaction_outcome"
                && event["message"]["details"]["outcome"] == "failed"
        })
        .expect("the reported outcome row");
    let row_content = serde_json::to_string(&events[row_at]["message"]["content"]).unwrap();
    assert!(row_content.contains(OVERFLOW_RECOVERY_FAILED));
    assert_eq!(events[row_at]["message"]["details"]["reason"], "overflow");
    let reported_at = events
        .iter()
        .position(|event| {
            event["type"] == "compaction_end"
                && event["reason"] == "overflow"
                && event["willRetry"] == false
        })
        .expect("the reported compaction_end event");
    assert!(
        retried_error_at < row_at && row_at < reported_at,
        "the reported row pair precedes the end event"
    );
    assert_eq!(
        events[reported_at]["errorMessage"],
        OVERFLOW_RECOVERY_FAILED
    );
    assert!(
        events[reported_at].get("errorSeverity").is_none(),
        "automatic failures carry no error severity"
    );
    assert_eq!(
        events[start_at],
        serde_json::json!({"type": "compaction_start", "reason": "overflow"}),
        "the start event carries the TS shape"
    );
}

/// The stale-overflow recovery across runs (the `--continue` shape,
/// verified against the TS binary): a run with compaction disabled leaves
/// the overflow error in the session; the resumed run's pre-turn arm
/// compacts before the admitted prompt, which then answers normally.
#[test]
fn print_mode_stale_overflow_recovers_before_the_next_prompt_after_a_resume() {
    let home = isolated_home();
    // Run one: compaction disabled, the probe overflows.
    write_compaction_settings(
        home.path(),
        &serde_json::json!({
            "compaction": { "enabled": false, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
    );
    let script = serde_json::json!({
        "responses": [{"text": "seed reply"}, overflow_error(0)]
    });
    let seed = format!("seed turn {}", "x".repeat(48_000));
    let probe = format!("overflow probe {}", "x".repeat(48_000));
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", &seed, &probe], &script);
    assert_eq!(code, 1, "stderr: {stderr}");
    assert!(stdout.is_empty());

    // Run two: the resumed session with compaction enabled — the pre-turn
    // arm compacts the stale overflow before the prompt runs.
    write_compaction_settings(home.path(), &compactable_settings());
    let script = serde_json::json!({
        "responses": [
            {"text": "the stale recovery summary"},
            {"text": "recovered after the resume"},
        ]
    });
    let (stdout, stderr, code) =
        run_in_home(home.path(), &["--continue", "-p", "next prompt"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(stdout, "recovered after the resume\n");
    assert!(stderr.is_empty(), "stderr: {stderr}");
    // The recovery compaction is durable in the resumed session file.
    let files = session_files(home.path());
    assert_eq!(files.len(), 1, "the resume reuses the session file");
    let entries = read_entries(&files[0]);
    let compactions = entries
        .iter()
        .filter(|entry| entry["type"] == "compaction")
        .count();
    assert_eq!(compactions, 1, "the pre-turn recovery compacted");
}

// ---------------------------------------------------------------------------
// The json event stream's TS parity surface (message_update, threshold
// compaction; verified against the TS binary's print
// json stream over the same scripted faux provider).
// ---------------------------------------------------------------------------

/// The streaming deltas (TS `message_update`): between the assistant's
/// `message_start` and `message_end`, the wire carries the slim
/// `assistantMessageEvent` deltas (`partial` never rides the wire) and the
/// partial assistant message accumulating per delta.
#[test]
fn print_mode_json_streams_the_message_update_deltas() {
    let home = isolated_home();
    let script = serde_json::json!({ "responses": ["a streamed answer"] });
    let (stdout, stderr, code) = run_in_home(home.path(), &["--mode", "json", "-p", "hi"], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();
    let start_at = events
        .iter()
        .position(|event| {
            event["type"] == "message_start" && event["message"]["role"] == "assistant"
        })
        .expect("the assistant message_start");
    let end_at = events
        .iter()
        .position(|event| event["type"] == "message_end" && event["message"]["role"] == "assistant")
        .expect("the assistant message_end");
    let updates: Vec<&serde_json::Value> = events[start_at..end_at]
        .iter()
        .filter(|event| event["type"] == "message_update")
        .collect();
    assert!(!updates.is_empty(), "the stream carries the deltas");
    // The delta protocol: text_start, text_delta..., text_end, each with
    // the content index, and no nested `partial` copy on the wire.
    assert_eq!(updates[0]["assistantMessageEvent"]["type"], "text_start");
    let last = updates.last().unwrap();
    assert_eq!(last["assistantMessageEvent"]["type"], "text_end");
    assert_eq!(
        last["assistantMessageEvent"]["content"],
        "a streamed answer"
    );
    for update in &updates {
        assert_eq!(update["assistantMessageEvent"]["contentIndex"], 0);
        assert!(update["assistantMessageEvent"].get("partial").is_none());
        assert_eq!(update["message"]["role"], "assistant");
    }
    // The partial message accumulates: the first delta's message is the
    // empty partial; the end delta carries the full text.
    assert_eq!(updates[0]["message"]["content"][0]["text"], "");
    assert_eq!(last["message"]["content"][0]["text"], "a streamed answer");
    // The event field order matches the TS stream (`MessageUpdateEvent`:
    // type, message, assistantMessageEvent) — the JSON map preserves
    // insertion order, so this is the wire byte order.
    let keys: Vec<&str> = updates[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(keys, ["type", "message", "assistantMessageEvent"]);
}

/// The threshold compaction arm (TS `_checkCompaction` Case 3): a settled
/// turn whose usage crosses the reserve headroom streams the
/// `compaction_start`/`compaction_end` pair with the `threshold` reason,
/// the client-facing result, and `willRetry: false`.
#[test]
fn print_mode_json_streams_the_threshold_compaction_pair() {
    let home = isolated_home();
    write_compaction_settings(
        home.path(),
        &serde_json::json!({
            "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
    );
    // A small context window so the crossing turn exceeds the threshold:
    // the seed turn (mostly the system prompt) stays below the combined
    // input+output ceiling (24k window - 4_096 output budget - 4_096
    // headroom floor = 15_808), and the ~15k-token crossing turn pushes
    // the context past it (the faux provider estimates usage from the
    // serialized context).
    let script = serde_json::json!({
        "contextWindow": 24000,
        "responses": [
            {"text": "seed reply"},
            {"text": "crossing reply"},
            {"text": "the compaction summary"},
        ]
    });
    let first = "seed turn".to_string();
    let second = format!("crossing turn {}", "x".repeat(60_000));
    let (stdout, stderr, code) = run_in_home(
        home.path(),
        &["--mode", "json", "-p", &first, &second],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();
    let start_at = events
        .iter()
        .position(|event| event["type"] == "compaction_start")
        .expect("the compaction_start event");
    assert_eq!(
        events[start_at],
        serde_json::json!({ "type": "compaction_start", "reason": "threshold" })
    );
    // The pair fires at the crossing turn's settled boundary (TS
    // `agent_end` order): after the second run ends, with no third run.
    let last_agent_end = events
        .iter()
        .rposition(|event| event["type"] == "agent_end")
        .expect("the last agent_end");
    assert!(last_agent_end < start_at);
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "turn_start")
            .count(),
        2,
        "exactly two runs"
    );
    let end_at = events
        .iter()
        .position(|event| event["type"] == "compaction_end")
        .expect("the compaction_end event");
    assert!(start_at < end_at);
    assert_eq!(events[end_at]["reason"], "threshold");
    assert_eq!(
        events[end_at]["result"]["summary"],
        "the compaction summary"
    );
    assert_eq!(events[end_at]["aborted"], false);
    assert_eq!(events[end_at]["willRetry"], false);
    assert!(events[end_at].get("errorMessage").is_none());
    // The compaction entry is durable.
    let files = session_files(home.path());
    assert_eq!(files.len(), 1);
    let entries = read_entries(&files[0]);
    assert!(
        entries.iter().any(|entry| entry["type"] == "compaction"),
        "the compaction persisted"
    );
}

/// The F2=0 regression (the settled boundary's threshold-stop continue): a
/// tool turn that crossed the threshold stops the loop with its tool results
/// unanswered, and the boundary's threshold compaction SKIPS as too short
/// (`keepRecentTokens` beyond the whole session: the cut is empty, so there is
/// nothing to summarize). The stop was the boundary's own, so the run must
/// still re-issue the turn and answer the tool results — the skip is benign
/// and never a reason to end on the unanswered tool call. Only
/// `MAX_SETTLED_BOUNDARY_CONTINUES` bounds the loop.
///
/// The pre-fix run printed nothing and exited 1 on the skipped-compaction row
/// alone (the last live message was the tool result, so the terminal selection
/// found no primary answer).
#[test]
fn print_mode_threshold_stop_continues_after_a_too_short_skip() {
    let home = isolated_home();
    write_compaction_settings(
        home.path(),
        &serde_json::json!({
            "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 100_000 }
        }),
    );
    // One tool call, then the answer. The faux provider estimates usage from
    // the serialized context (chars/4), so the ~60k-char prompt puts the tool
    // turn over the 15_808-token threshold (24k window - 16_384 output budget
    // - 4_096 headroom floor) and the stop fires with a tool result pending.
    let script = serde_json::json!({
        "contextWindow": 24000,
        "responses": [
            { "content": [ { "type": "toolCall", "name": "nonexistent_probe_tool", "arguments": {} } ] },
            { "text": "the final answer after the continue" },
        ]
    });
    let prompt = format!(
        "call the probe tool once then answer {}",
        "x".repeat(60_000)
    );
    let (stdout, stderr, code) =
        run_in_home(home.path(), &["--mode", "json", "-p", &prompt], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()
        .unwrap();
    // The threshold arm ran at the settled tool turn and skipped as too short.
    let start_at = events
        .iter()
        .position(|event| event["type"] == "compaction_start" && event["reason"] == "threshold")
        .expect("the threshold compaction_start event");
    let skipped_at = events
        .iter()
        .position(|event| {
            event["type"] == "compaction_end"
                && event["reason"] == "threshold"
                && event["errorMessage"]
                    .as_str()
                    .is_some_and(|text| text.contains("Session is too short to compact"))
        })
        .expect("the skipped threshold compaction_end event");
    assert!(start_at < skipped_at);
    // The skipped compaction did not block the continue: a second run re-
    // issued on the stopped context and the tool results got their answer.
    assert_eq!(
        events
            .iter()
            .filter(|event| event["type"] == "turn_start")
            .count(),
        2,
        "the owed continue ran a second turn"
    );
    let answers: Vec<&serde_json::Value> = events
        .iter()
        .filter(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["stopReason"] == "stop"
        })
        .collect();
    assert_eq!(answers.len(), 1, "one settled final answer");
    assert_eq!(
        answers[0]["message"]["content"][0]["text"],
        "the final answer after the continue"
    );
    // Exactly one continue ran, and it settled: the answer's own boundary
    // re-ran the threshold arm (the skip leaves the context due, so its
    // disclosure pair trails the last `agent_end`) but the answered turn
    // ended the loop — no further run.
    let answer_at = events
        .iter()
        .rposition(|event| {
            event["type"] == "message_end"
                && event["message"]["role"] == "assistant"
                && event["message"]["stopReason"] == "stop"
        })
        .expect("the final answer");
    assert!(
        events[..answer_at]
            .iter()
            .filter(|event| event["type"] == "turn_start")
            .count()
            <= 2,
        "the boundary issued at most one continue"
    );
    assert_eq!(
        events[answer_at..]
            .iter()
            .filter(|event| event["type"] == "turn_start")
            .count(),
        0,
        "nothing ran after the answered turn settled"
    );
    // The skip stays a durable disclosure, not a failure: the row rides the
    // session, and the run exits 0 with the answer.
    let entries = read_entries(&session_files(home.path())[0]);
    let rows = entries
        .iter()
        .filter(|entry| entry["customType"] == "compaction_outcome")
        .collect::<Vec<_>>();
    assert!(!rows.is_empty(), "the skip is disclosed durably");
    assert!(
        rows.iter()
            .all(|row| row["details"]["outcome"] == "skipped"),
        "a benign skip is never recorded as a failure: {rows:?}"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["type"] == "message" && entry["message"]["role"] == "toolResult"),
        "the tool result is part of the answered context"
    );
}

/// The same shape in text mode: the skipped threshold compaction surfaces on
/// stderr and the run still prints the final answer with exit 0 (pre-fix this
/// printed nothing and exited 1 on the skipped row).
#[test]
fn print_mode_text_prints_the_answer_after_a_too_short_skip() {
    let home = isolated_home();
    write_compaction_settings(
        home.path(),
        &serde_json::json!({
            "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 100_000 }
        }),
    );
    let script = serde_json::json!({
        "contextWindow": 24000,
        "responses": [
            { "content": [ { "type": "toolCall", "name": "nonexistent_probe_tool", "arguments": {} } ] },
            { "text": "the final answer after the continue" },
        ]
    });
    let prompt = format!(
        "call the probe tool once then answer {}",
        "x".repeat(60_000)
    );
    let (stdout, stderr, code) = run_in_home(home.path(), &["-p", &prompt], &script);
    assert_eq!(code, 0, "stderr: {stderr}");
    assert_eq!(
        stdout, "the final answer after the continue\n",
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("Auto-compaction skipped: Session is too short to compact"),
        "the skip is disclosed on stderr: {stderr}"
    );
}

/// Hierarchical rolling summarization (settings `compaction.hierarchical`):
/// with a small window, each crossing turn folds the oldest tier into a
/// tier-tagged compaction entry, and once two T1 summaries have accumulated a
/// further crossing re-summarizes them into a T2 summary-of-summaries. The
/// session file therefore holds tiered summaries (T1, T1, T2).
#[test]
fn print_mode_hierarchical_compaction_promotes_tiers() {
    let home = isolated_home();
    write_compaction_settings(
        home.path(),
        &serde_json::json!({
            "compaction": { "enabled": true, "reserveTokens": 1, "keepRecentTokens": 10 }
        }),
    );
    // A small window so each big turn crosses the threshold; the big turns are
    // large enough that the third crossing is past the T2 ratio with two T1
    // summaries already accumulated, triggering a T1 -> T2 promotion.
    let script = serde_json::json!({
        "contextWindow": 24000,
        "repeatLastResponse": true,
        "responses": [
            {"text": "seed reply"},
            {"text": "crossing reply one"},
            {"text": "T1 summary one"},
            {"text": "crossing reply two"},
            {"text": "T1 summary two"},
            {"text": "crossing reply three"},
            {"text": "T2 summary of summaries"},
        ]
    });
    let seed = "seed turn".to_string();
    let big = |n: &str| format!("crossing turn {n} {}", "x".repeat(120_000));
    let (_stdout, stderr, code) = run_in_home(
        home.path(),
        &["-p", &seed, &big("one"), &big("two"), &big("three")],
        &script,
    );
    assert_eq!(code, 0, "stderr: {stderr}");
    let files = session_files(home.path());
    assert_eq!(files.len(), 1);
    let entries = read_entries(&files[0]);
    let tiers: Vec<u64> = entries
        .iter()
        .filter(|entry| entry["type"] == "compaction")
        .filter_map(|entry| entry["details"]["hierarchicalTier"].as_u64())
        .collect();
    assert_eq!(tiers.len(), 3, "three tiered compactions: {tiers:?}");
    assert_eq!(
        tiers.iter().filter(|tier| **tier == 1).count(),
        2,
        "two T1 summaries: {tiers:?}"
    );
    assert!(tiers.contains(&2), "a T2 promotion happened: {tiers:?}");
}
