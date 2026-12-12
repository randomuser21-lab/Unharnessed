fn main() -> std::process::ExitCode {
    // Allocator tuning before any thread spawns: the session-load and
    // attach-snapshot phases are large transient bursts, and glibc's
    // per-thread arenas otherwise keep each burst's high-water pages
    // resident for the process lifetime.
    uh_types::memory_release::cap_thread_arenas();
    // The harness diagnostic log: installed before the first argument is
    // read so every mode's lifecycle lands in `<agentDir>/logs/harness.jsonl`
    // (file-only - the terminal UI owns the terminal). `UNHARNESSED_LOG=off`
    // installs nothing.
    let _log = uh_cli::init_logging();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = uh_cli::main_with_runtime(&args);
    // Return the code instead of `process::exit`: destructors and the stdio
    // flush run on the way out. There is nothing to flush in the log sink
    // itself (`_log` is just the path; every line is one unbuffered write and
    // the sink lives in a static that never drops). Internal codes are 0/1,
    // clamped into the `u8` range `ExitCode` carries.
    std::process::ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(0))
}
