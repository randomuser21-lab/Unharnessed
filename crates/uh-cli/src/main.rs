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
    // `args_os`, not `args`: the iterator panics on a non-UTF8 argument
    // before any catch_unwind wrapper exists. Non-UTF8 argv is a clean
    // usage error, not a panic.
    let mut args: Vec<String> = Vec::new();
    for arg in std::env::args_os().skip(1) {
        match arg.into_string() {
            Ok(arg) => args.push(arg),
            Err(_) => {
                eprintln!("Error: invalid UTF-8 in command-line argument");
                return std::process::ExitCode::from(2);
            }
        }
    }
    let code = uh_cli::main_with_runtime(&args);
    // Return the code instead of `process::exit`: destructors and the stdio
    // flush run on the way out. There is nothing to flush in the log sink
    // itself (`_log` is just the path; every line is one unbuffered write and
    // the sink lives in a static that never drops). Internal codes are 0/1,
    // clamped into the `u8` range `ExitCode` carries.
    std::process::ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(0))
}
