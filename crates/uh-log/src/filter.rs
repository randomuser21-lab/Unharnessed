//! The parsed `UNHARNESSED_LOG` value: a default level plus per-target
//! overrides, and the level vocabulary they parse from.

use tracing::level_filters::LevelFilter;
use tracing::Metadata;

// ---------------------------------------------------------------------------
// Filter
// ---------------------------------------------------------------------------

/// The parsed `UNHARNESSED_LOG` value: a default level plus per-target
/// overrides.
#[derive(Debug)]
pub(crate) struct Filter {
    pub(crate) default: LevelFilter,
    pub(crate) directives: Vec<(String, LevelFilter)>,
    /// The directives `parse` could not use, in the order they appeared. The
    /// sink reports them in its own log: a directive dropped in silence turns
    /// a typo (`debu`, `of`) into a different log than the one asked for.
    pub(crate) rejected: Vec<String>,
}

impl Filter {
    pub(crate) fn parse(spec: &str) -> Self {
        let mut default = None;
        let mut directives: Vec<(String, LevelFilter)> = Vec::new();
        let mut rejected = Vec::new();
        for part in spec.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((target, level)) = part.split_once('=') {
                // A trailing `::` names the same subtree as the prefix alone:
                // `uh_core::=debug` must not become a prefix no target can
                // match (`uh_core::` plus a segment boundary).
                let target = target.trim().trim_end_matches("::");
                if target.is_empty() || target.contains('[') {
                    // EnvFilter's span/field syntax (`uh_core[span]=debug`) and
                    // an empty target (`=trace`) name nothing a module path
                    // here can match: keeping them would only raise the level
                    // hint for the whole process.
                    rejected.push(part.to_string());
                    continue;
                }
                match parse_level(level.trim()) {
                    // The last directive for a target wins, so appending a more
                    // restrictive one can switch a subtree off:
                    // `info,uh_core=debug,uh_core=off` ends at `off`.
                    Some(level) => {
                        match directives.iter_mut().find(|(name, _)| name == target) {
                            Some(slot) => slot.1 = level,
                            None => directives.push((target.to_string(), level)),
                        }
                    }
                    None => rejected.push(part.to_string()),
                }
            } else if let Some(level) = parse_level(part) {
                default = Some(level);
            } else {
                // A bare word that is not a level: a typo, or EnvFilter's
                // bare-target form, which this sink does not support.
                rejected.push(part.to_string());
            }
        }
        // Most specific first: `level_enabled` then stops at the first match
        // instead of walking the whole list on every event and span.
        directives.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
        Self {
            default: default.unwrap_or(LevelFilter::INFO),
            directives,
            rejected,
        }
    }

    /// Nothing can pass: a default of `off` and no directive that turns any
    /// target back on. Testing the directives for emptiness instead would
    /// install a sink for `off,uh_core=off` whose every `enabled()` is false:
    /// a file path reported, a filter scan paid on every callsite, and no
    /// event ever written.
    pub(crate) fn is_off(&self) -> bool {
        self.max_level() == LevelFilter::OFF
    }

    /// The most verbose level any entry can produce, the `max_level_hint` the
    /// callsites use to skip work. `off` is the most restrictive filter, not
    /// the most verbose one, so an `off` directive never raises the hint.
    pub(crate) fn max_level(&self) -> LevelFilter {
        let mut max = self.default;
        for (_, level) in &self.directives {
            if *level != LevelFilter::OFF && *level > max {
                max = *level;
            }
        }
        max
    }

    /// The longest matching target prefix wins, so
    /// `info,uh_core::mcp=debug` is `debug` under `uh_core::mcp` and `info`
    /// everywhere else.
    pub(crate) fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.level_enabled(*metadata.level(), metadata.target())
    }

    /// The same decision on the level and target alone, so the precedence
    /// rules are testable without building a callsite.
    pub(crate) fn level_enabled(&self, level: tracing::Level, target: &str) -> bool {
        for (prefix, max) in &self.directives {
            if matches_prefix(target, prefix) {
                return LevelFilter::from(level) <= *max;
            }
        }
        LevelFilter::from(level) <= self.default
    }
}

/// Whether a directive target covers a callsite's module path: the path itself,
/// or a prefix ending on a `::` segment boundary, so `uh_core::mcp` covers
/// `uh_core::mcp::manager` but never `uh_core::mcp2` (`EnvFilter` matches that
/// one, which silently widens a directive).
fn matches_prefix(target: &str, prefix: &str) -> bool {
    target == prefix
        || (target.len() > prefix.len()
            && target.starts_with(prefix)
            && target.as_bytes()[prefix.len()] == b':')
}

/// The level vocabulary: `LevelFilter`'s own — `error`..`trace` and `0`..`5`,
/// case-insensitive, with the numeric spellings `LevelFilter::from_str` also
/// takes (`01`, `+1`) — plus `none` as an alias of `off`. An empty value is
/// rejected rather than read as tracing's `ERROR` default: `uh_core=` is a
/// typo or a half-written `EnvFilter` TRACE directive, not a request for
/// errors.
fn parse_level(value: &str) -> Option<LevelFilter> {
    if value.eq_ignore_ascii_case("none") {
        return Some(LevelFilter::OFF);
    }
    if value.is_empty() {
        return None;
    }
    value.parse().ok()
}
