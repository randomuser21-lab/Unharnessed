//! Resolve config values: `!command` (successful results are cached),
//! env var, or literal.
//! Port of resolve-config-value.ts.
//!
//! A `!command` fragment is a shell snippet by design (TS compatibility):
//! the operator's own local config supplies it, so executing it in a
//! shell is the feature, not injection. The fragment may embed a secret
//! literal, though, so it must never travel in a child's argv
//! (world-readable in `ps` / `/proc/<pid>/cmdline` to every local user).
//! It is fed to the shell over a stdin pipe instead (see
//! [`bash_stdin_script`]); on the Windows `cmd.exe` fallback, where no
//! equivalent stdin-eval exists, it travels in an environment variable
//! behind a fixed `%VAR%` template.

use std::collections::HashMap;
use std::sync::Mutex;

use anyhow::Result;

static COMMAND_RESULT_CACHE: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);

/// Resolve a config value: `!command` executes and caches successful
/// results; otherwise the environment wins over the literal string
/// (set-but-empty means missing).
pub fn resolve_config_value(config: &str) -> Option<String> {
    if let Some(command) = config.strip_prefix('!') {
        return execute_command(config, command);
    }
    resolve_env_or_literal(config)
}

/// Never-cached variant used when a command key was marked stale.
pub fn resolve_config_value_uncached(config: &str) -> Option<String> {
    if let Some(command) = config.strip_prefix('!') {
        return run_command(command);
    }
    resolve_env_or_literal(config)
}

/// Unset env var falls back to the literal string; set-but-empty is a missing
/// credential (never the variable name).
fn resolve_env_or_literal(config: &str) -> Option<String> {
    match std::env::var(config) {
        Ok(value) if !value.is_empty() => Some(value),
        Ok(_) => None,
        Err(_) => Some(config.to_string()),
    }
}

fn execute_command(cache_key: &str, command: &str) -> Option<String> {
    let mut cache = COMMAND_RESULT_CACHE.lock().unwrap();
    let cache = cache.get_or_insert_with(HashMap::new);
    if let Some(cached) = cache.get(cache_key) {
        return Some(cached.clone());
    }
    let value = run_command(command);
    // A command that produced no value is not a resolution: a locked
    // keychain, a missing network, or a rotated secret must be retried on
    // the next lookup instead of pinning the failure for the lifetime of
    // the process (TS #2497).
    if let Some(value) = &value {
        cache.insert(cache_key.to_string(), value.clone());
    }
    value
}

fn run_command(command: &str) -> Option<String> {
    // Hidden spawn (see `hidden_spawn`): stdout captured, stderr suppressed.
    // A spawn failure resolves to no value: log it first so the failure
    // is diagnosable instead of discarding the `Err`. Never log
    // `command` itself -- it may embed a secret literal.
    let output = match hidden_spawn(command) {
        Ok(Some(output)) => output,
        Ok(None) => return None,
        Err(error) => {
            tracing::debug!(
                event = "resolve_config_value_command_spawn_failed",
                error = %error,
                "hidden_spawn failed for config value command"
            );
            return None;
        }
    };
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!value.is_empty()).then_some(value)
}

/// Fixed wrapper fed to `bash -s` over stdin: the argv is only
/// `bash -s`, never the command text.
///
/// `eval "$(cat <<'DELIM' ... DELIM )"` reconstructs the original
/// `bash -c <command>` semantics: the quoted heredoc delivers the
/// command verbatim (no expansion while it is collected), `eval` runs
/// it in the current shell (so `exit`, a trailing failure, and grouping
/// behave as with `-c`), and by the time it runs the shell has consumed
/// the whole script, so the command's stdin is at EOF exactly as it was
/// under `Stdio::null()` - a command reading stdin gets nothing rather
/// than leftover script. The delimiter is lengthened until no line of
/// the command equals it, so a command containing the delimiter line
/// cannot terminate the heredoc early.
fn bash_stdin_script(command: &str) -> String {
    let mut delimiter = "UH_CONFIG_VALUE_COMMAND_EOF".to_string();
    while command.lines().any(|line| line == delimiter) {
        delimiter.push('X');
    }
    format!("eval \"$(cat <<'{delimiter}'\n{command}\n{delimiter}\n)\"\n")
}

/// Spawn `command` (already configured with its fixed argv) with the
/// script on a stdin pipe, stdout captured and stderr suppressed.
/// The script is written from a side thread so a shell that produces
/// output while still reading stdin cannot deadlock on full pipes;
/// the thread finishes on EOF or broken pipe, whichever comes first.
#[cfg(any(unix, windows))]
fn run_via_stdin(
    mut command: std::process::Command,
    script: &str,
) -> std::io::Result<std::process::Output> {
    use std::io::Write;
    use std::process::Stdio;
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let script = script.to_owned();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(script.as_bytes());
    });
    let output = child.wait_with_output()?;
    let _ = writer.join();
    Ok(output)
}

/// Environment variable carrying the command text to the Windows
/// `cmd.exe` fallback (see `hidden_spawn` there).
#[cfg(windows)]
const CONFIG_COMMAND_ENV: &str = "UH_CONFIG_VALUE_COMMAND";

/// Hidden command execution for `!command` config values.
///
/// TS `resolve-config-value`: Unix runs the default shell; Windows tries
/// the configured shell first (`getShellConfig`) and falls back to
/// `ComSpec` (Node `execSync`'s shell) when the configured shell is missing.
/// On every path the command text stays out of argv: bash shells receive
/// it over the stdin pipe ([`bash_stdin_script`]), and `cmd.exe` receives
/// it through [`CONFIG_COMMAND_ENV`] behind the fixed template
/// `%UH_CONFIG_VALUE_COMMAND%` (percent patterns inside the command text
/// itself are therefore taken literally there, not re-expanded).
#[cfg(unix)]
fn hidden_spawn(command: &str) -> Result<Option<std::process::Output>> {
    use std::process::Command;
    let mut bash = Command::new("bash");
    bash.arg("-s");
    let output = run_via_stdin(bash, &bash_stdin_script(command))?;
    Ok(Some(output))
}

#[cfg(windows)]
fn hidden_spawn(command: &str) -> Result<Option<std::process::Output>> {
    use std::process::{Command, Stdio};
    if let Ok(config) = crate::platform::get_shell_config(None) {
        // `get_shell_config` on Windows always resolves a bash, whose
        // fixed args were `-c`; `-s` is the same shell reading the
        // (secret-bearing) script from stdin instead of argv.
        let mut shell = Command::new(&config.shell);
        shell.arg("-s");
        match run_via_stdin(shell, &bash_stdin_script(command)) {
            Ok(output) => return Ok(Some(output)),
            // ENOENT: the configured shell is missing; other spawn errors
            // are `executed` with no value (TS `executeWithConfiguredShell`).
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::debug!(
                    event = "resolve_config_value_command_spawn_failed",
                    error = %error,
                    "configured shell failed to spawn for config value command"
                );
                return Ok(None);
            }
        }
    }
    let comspec = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".to_string());
    let output = Command::new(comspec)
        .args(["/d", "/s", "/c"])
        .arg(format!("%{CONFIG_COMMAND_ENV}%"))
        .env(CONFIG_COMMAND_ENV, command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    Ok(Some(output))
}

#[cfg(not(any(unix, windows)))]
fn hidden_spawn(_command: &str) -> Result<Option<std::process::Output>> {
    anyhow::bail!("config value command execution is not implemented on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_or_literal_semantics() {
        // Literal when the variable is unset.
        let key = "UH_TEST_DEFINITELY_UNSET_VAR";
        assert_eq!(resolve_env_or_literal(key), Some(key.to_string()));
    }

    #[test]
    fn command_resolution_and_cache() {
        let value = resolve_config_value("!echo resolved-value");
        assert_eq!(value.as_deref(), Some("resolved-value"));
        // A successful command runs once per process (the cache holds it).
        assert_eq!(
            resolve_config_value("!echo resolved-value").as_deref(),
            Some("resolved-value")
        );

        // A failing command resolves to None and is retried on every
        // lookup (TS #2497: a locked keychain or a transient failure must
        // not disable the credential for the process lifetime). The
        // counter proves each lookup re-ran the command.
        let counter = std::env::temp_dir().join(format!("uh-resolve-retry-{}", std::process::id()));
        let _ = std::fs::remove_file(&counter);
        let command = format!("echo x >> {} ; exit 1", counter.display());
        for _ in 0..3 {
            assert_eq!(resolve_config_value(&format!("!{command}")), None);
        }
        let runs = std::fs::read_to_string(&counter).map_or(0, |text| text.lines().count());
        let _ = std::fs::remove_file(&counter);
        assert_eq!(runs, 3, "failed commands are re-run on each lookup");
    }

    #[test]
    fn stdin_script_carries_command_verbatim_off_argv() {
        // Failure list: delimiter-as-a-line (would end the heredoc early
        // and truncate the command), expansions that must survive until
        // `eval` runs them (not while the heredoc is collected), and an
        // empty command.
        let command = "echo $HOME $(echo nested) 'sq'";
        let script = bash_stdin_script(command);
        assert!(
            script.starts_with("eval \"$(cat <<'UH_CONFIG_VALUE_COMMAND_EOF'\n"),
            "fixed wrapper, command not in argv: {script}"
        );
        assert!(script.contains(command), "command verbatim: {script}");
        assert!(script.ends_with("UH_CONFIG_VALUE_COMMAND_EOF\n)\"\n"));

        let colliding = "echo first\nUH_CONFIG_VALUE_COMMAND_EOF\necho last";
        let script = bash_stdin_script(colliding);
        assert!(
            script.contains("<<'UH_CONFIG_VALUE_COMMAND_EOFX'"),
            "delimiter lengthened past the colliding line: {script}"
        );
        assert!(script.contains(colliding));

        assert_eq!(
            bash_stdin_script(""),
            "eval \"$(cat <<'UH_CONFIG_VALUE_COMMAND_EOF'\n\nUH_CONFIG_VALUE_COMMAND_EOF\n)\"\n"
        );
    }

    #[test]
    fn command_through_stdin_pipe_keeps_old_semantics() {
        // Failure list: a command reading its stdin must see EOF (as
        // under the old `Stdio::null()`), not the wrapper script; a
        // command carrying its own heredoc must run unchanged; a
        // syntax error must resolve to None, not to partial output.
        assert_eq!(resolve_config_value("!cat"), None);
        assert_eq!(
            resolve_config_value("!cat <<'UH_INNER_EOF'\ninner-value\nUH_INNER_EOF").as_deref(),
            Some("inner-value")
        );
        assert_eq!(resolve_config_value("!echo ("), None);
        assert_eq!(
            resolve_config_value("!printf 'a  b\\n c'").as_deref(),
            Some("a  b\n c")
        );
    }
}
