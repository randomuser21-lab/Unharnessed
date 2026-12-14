//! Product-wide constants and environment handling.

use std::path::PathBuf;

/// The user-facing application name (`piConfig.name` in package.json).
pub const APP_NAME: &str = "unharnessed";

/// The agent state directory name (`piConfig.configDir` in package.json).
pub const CONFIG_DIR_NAME: &str = ".unharnessed";

/// `UNHARNESSED_CODING_AGENT_DIR`: overrides the agent state directory.
pub const ENV_AGENT_DIR: &str = "UNHARNESSED_CODING_AGENT_DIR";

/// `UNHARNESSED_SESSION_DIR`: overrides the session directory.
pub const ENV_SESSION_DIR: &str = "UNHARNESSED_SESSION_DIR";

/// `UNHARNESSED_CODING_AGENT_SESSION_DIR`: legacy session-dir override.
pub const ENV_LEGACY_SESSION_DIR: &str = "UNHARNESSED_CODING_AGENT_SESSION_DIR";

/// The version compiled into this build, used when no packaged manifest
/// overrides it (dev checkouts, cargo target dirs).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The product version: the packaged `package.json` manifest next to the
/// executable wins (TS `VERSION` reads `getPackageJsonPath()` at runtime, so
/// a repackaged release reports the pinned manifest version), falling back
/// to the compiled-in version.
pub fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| match packaged_manifest_version() {
        Some(version) => version,
        None => crate::config::VERSION.to_string(),
    })
}

/// The packaged package-dir (`UNHARNESSED_PACKAGE_DIR` wins, else the directory of
/// the executable — the TS `getPackageDir` bun-binary layout).
fn package_dir() -> PathBuf {
    if let Ok(env_dir) = std::env::var("UNHARNESSED_PACKAGE_DIR") {
        if !env_dir.is_empty() {
            return expand_tilde_path(&env_dir);
        }
    }
    uh_types::platform::executable_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn packaged_manifest_version() -> Option<String> {
    let manifest = std::fs::read_to_string(package_dir().join("package.json")).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&manifest).ok()?;
    let version = parsed.get("version")?.as_str()?.trim();
    valid_version(version).then(|| version.to_string())
}

/// A packaged version must be a plain token: no control chars/newlines
/// (it flows to the terminal on `--version`) and bounded length.
fn valid_version(version: &str) -> bool {
    !version.is_empty()
        && version.len() <= 64
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

/// Expand a leading `~` or `~/` segment against the home directory
/// (TS `expandTildePath`).
pub fn expand_tilde_path(path: &str) -> PathBuf {
    let Some(home) = uh_types::platform::home_dir() else {
        return PathBuf::from(path);
    };
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(path)
}

/// The agent state directory, honoring `UNHARNESSED_CODING_AGENT_DIR`.
///
/// It emits nothing: `init_logging` logs the resolved directory *after* the
/// sink is installed, because an event emitted from here runs as an argument of
/// that very `init` call and was always lost.
pub fn get_agent_dir() -> PathBuf {
    match std::env::var(ENV_AGENT_DIR) {
        Ok(dir) if !dir.is_empty() => expand_tilde_path(&dir),
        _ => uh_types::platform::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(CONFIG_DIR_NAME),
    }
}

/// The session directory override from the environment, if any.
pub fn get_session_dir_env_override() -> Option<PathBuf> {
    // An empty primary var does not block the legacy fallback.
    let non_empty = |value: String| (!value.is_empty()).then_some(value);
    let override_dir = std::env::var(ENV_SESSION_DIR)
        .ok()
        .and_then(non_empty)
        .or_else(|| std::env::var(ENV_LEGACY_SESSION_DIR).ok().and_then(non_empty))
        .map(|value| expand_tilde_path(&value));
    tracing::debug!(
        target: "harness.cli",
        event = "cli_session_dir",
        path = override_dir.as_ref().map_or_else(|| "-".to_string(), |dir| dir.display().to_string()),
    );
    override_dir
}

/// The env-mutating tests serialize on one lock: both HOME mutators in
/// this crate's test binary take it.
#[cfg(test)]
pub(crate) fn env_lock() -> parking_lot::MutexGuard<'static, ()> {
    static LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    LOCK.lock()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_tilde() {
        let _env = env_lock();
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(expand_tilde_path("~"), PathBuf::from("/home/tester"));
        assert_eq!(
            expand_tilde_path("~/sessions"),
            PathBuf::from("/home/tester/sessions")
        );
        assert_eq!(expand_tilde_path("/abs/path"), PathBuf::from("/abs/path"));
        assert_eq!(expand_tilde_path("~foo"), PathBuf::from("~foo"));
    }
    #[test]
    fn packaged_version_charset_is_validated() {
        assert!(valid_version("1.2.3"));
        assert!(valid_version("0.9.12+8ddbab9d2"));
        assert!(!valid_version(""));
        assert!(!valid_version("1.0\nrm -rf"));
        assert!(!valid_version("1.0\x1b[31m"));
        assert!(!valid_version(&"x".repeat(65)));
    }

}