fn main() {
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
    let code = uh_cli::main_with_runtime(&args, &uh_cli::PrintRuntime);
    std::process::exit(code);
}
