//! Resource-filter patterns: plain and glob includes, `!` excludes, and the
//! `+`/`-` force-include/force-exclude override forms, applied against paths
//! relative to a base directory.
//!
//! Matching is minimatch-compatible via globset with literal separators:
//! `*` and `?` never cross `/`, `**` spans segments, character classes and
//! brace alternates work. A pattern that fails to compile matches nothing
//! (the TS product treats invalid patterns as non-matches).

use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};

/// True when the entry is a pattern rather than a plain path: `!`/`+`/`-`
/// override prefixes or glob metacharacters.
#[must_use]
pub fn is_pattern(entry: &str) -> bool {
    entry.starts_with('!')
        || entry.starts_with('+')
        || entry.starts_with('-')
        || entry.contains('*')
        || entry.contains('?')
}

/// True when the entry is one of the `!`/`+`/`-` override forms.
pub(crate) fn is_override_pattern(entry: &str) -> bool {
    entry.starts_with('!') || entry.starts_with('+') || entry.starts_with('-')
}

/// The `+`/`-` entries that name a path by its absolute path: they mean
/// that one skill wherever it is found.
pub(crate) fn absolute_overrides(entries: &[String]) -> impl Iterator<Item = &String> {
    entries.iter().filter(|entry| {
        entry
            .strip_prefix('+')
            .or_else(|| entry.strip_prefix('-'))
            .is_some_and(|path| Path::new(path).is_absolute())
    })
}

/// Split entries into plain paths and patterns.
pub(crate) fn split_patterns(entries: &[String]) -> (Vec<String>, Vec<String>) {
    let mut plain = Vec::new();
    let mut patterns = Vec::new();
    for entry in entries {
        if is_pattern(entry) {
            patterns.push(entry.clone());
        } else {
            plain.push(entry.clone());
        }
    }
    (plain, patterns)
}

/// The `!`/`+`/`-` entries of a pattern list.
fn override_patterns(patterns: &[String]) -> Vec<String> {
    patterns
        .iter()
        .filter(|pattern| is_override_pattern(pattern))
        .cloned()
        .collect()
}

fn to_posix(value: &str) -> String {
    value.replace('\\', "/")
}

fn path_to_posix(path: &Path) -> String {
    to_posix(&path.to_string_lossy())
}

/// A glob compiled once for reuse across every candidate path.
struct CompiledGlob {
    matcher: Option<GlobMatcher>,
}

impl CompiledGlob {
    /// Compile a posix-normalized pattern; a pattern that fails to compile
    /// matches nothing.
    fn new(pattern: &str) -> Self {
        let normalized = to_posix(pattern);
        let matcher = GlobBuilder::new(&normalized)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .ok()
            .map(|glob| glob.compile_matcher());
        Self { matcher }
    }

    fn is_match(&self, value: &str) -> bool {
        self.matcher
            .as_ref()
            .is_some_and(|matcher| matcher.is_match(value))
    }
}

/// The patterns of a list, each compiled once (posix-normalized, invalid
/// patterns kept as never-matching entries so order is preserved).
fn compile_patterns(patterns: &[String]) -> Vec<CompiledGlob> {
    patterns.iter().map(|pattern| CompiledGlob::new(pattern)).collect()
}

/// The relative-path, basename, and full-path match candidates for a file,
/// plus the parent-directory candidates when the file is a `SKILL.md` (the
/// skill is named by its directory, so patterns may target either).
struct MatchCandidates {
    rel: String,
    name: String,
    full: String,
    parent_rel: Option<String>,
    parent_name: Option<String>,
    parent_full: Option<String>,
}

fn match_candidates(file_path: &Path, base_dir: &Path) -> MatchCandidates {
    let name = file_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_skill_file = name == "SKILL.md";
    let (parent_rel, parent_name, parent_full) = if is_skill_file {
        let parent = file_path.parent().unwrap_or(file_path);
        (
            Some(super::super::source::path_relative(base_dir, parent)),
            Some(
                parent
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            ),
            Some(path_to_posix(parent)),
        )
    } else {
        (None, None, None)
    };
    MatchCandidates {
        rel: super::super::source::path_relative(base_dir, file_path),
        name,
        full: path_to_posix(file_path),
        parent_rel,
        parent_name,
        parent_full,
    }
}

impl MatchCandidates {
    /// Every string the pattern list is tested against, in matching order.
    fn values(&self) -> impl Iterator<Item = &str> {
        [
            Some(self.rel.as_str()),
            Some(self.name.as_str()),
            Some(self.full.as_str()),
            self.parent_rel.as_deref(),
            self.parent_name.as_deref(),
            self.parent_full.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
}

/// True when the file matches any of the already-compiled glob patterns,
/// tested against its path relative to the base dir, its basename, and its
/// full path (plus the parent-directory forms for `SKILL.md` files).
fn matches_any_compiled(candidates: &MatchCandidates, patterns: &[CompiledGlob]) -> bool {
    patterns
        .iter()
        .any(|pattern| candidates.values().any(|value| pattern.is_match(value)))
}

/// Strip a leading `./` and normalize separators (exact-pattern form).
fn normalize_exact_pattern(pattern: &str) -> String {
    let stripped = pattern
        .strip_prefix("./")
        .or_else(|| pattern.strip_prefix(".\\"))
        .unwrap_or(pattern);
    to_posix(stripped)
}

/// True when the file equals any exact pattern: its path relative to the
/// base dir or its full path (plus parent-directory forms for `SKILL.md`).
pub(crate) fn matches_any_exact_pattern(
    file_path: &Path,
    patterns: &[String],
    base_dir: &Path,
) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let candidates = match_candidates(file_path, base_dir);
    patterns.iter().any(|pattern| {
        let normalized = normalize_exact_pattern(pattern);
        normalized == candidates.rel
            || normalized == candidates.full
            || candidates.parent_rel.as_deref() == Some(normalized.as_str())
            || candidates.parent_full.as_deref() == Some(normalized.as_str())
    })
}

/// The `!`/`+`/`-` override lists, each glob compiled once.
struct CompiledOverrides {
    excludes: Vec<CompiledGlob>,
    force_includes: Vec<String>,
    force_excludes: Vec<String>,
}

impl CompiledOverrides {
    fn new(patterns: &[String]) -> Self {
        let overrides = override_patterns(patterns);
        let excludes: Vec<String> = overrides
            .iter()
            .filter_map(|pattern| pattern.strip_prefix('!'))
            .map(str::to_string)
            .collect();
        let force_includes: Vec<String> = overrides
            .iter()
            .filter_map(|pattern| pattern.strip_prefix('+'))
            .map(str::to_string)
            .collect();
        let force_excludes: Vec<String> = overrides
            .iter()
            .filter_map(|pattern| pattern.strip_prefix('-'))
            .map(str::to_string)
            .collect();
        Self {
            excludes: compile_patterns(&excludes),
            force_includes,
            force_excludes,
        }
    }

    fn is_empty(&self) -> bool {
        self.excludes.is_empty()
            && self.force_includes.is_empty()
            && self.force_excludes.is_empty()
    }
}

/// Override-only enablement: `!` excludes, `+` force-includes (exact),
/// `-` force-excludes (exact, applied last).
pub(crate) fn is_enabled_by_overrides(
    file_path: &Path,
    patterns: &[String],
    base_dir: &Path,
) -> bool {
    let overrides = CompiledOverrides::new(patterns);
    if overrides.is_empty() {
        return true;
    }
    let candidates = match_candidates(file_path, base_dir);
    let mut enabled = true;
    if !overrides.excludes.is_empty()
        && matches_any_compiled(&candidates, &overrides.excludes)
    {
        enabled = false;
    }
    if !overrides.force_includes.is_empty()
        && matches_any_exact_pattern(file_path, &overrides.force_includes, base_dir)
    {
        enabled = true;
    }
    if !overrides.force_excludes.is_empty()
        && matches_any_exact_pattern(file_path, &overrides.force_excludes, base_dir)
    {
        enabled = false;
    }
    enabled
}

/// Apply include/exclude/force-include/force-exclude patterns to a list of
/// paths and return the enabled ones (input order preserved).
///
/// Order of application: includes, excludes, force-includes, force-excludes.
pub(crate) fn apply_patterns(
    all_paths: &[PathBuf],
    patterns: &[String],
    base_dir: &Path,
) -> Vec<PathBuf> {
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut force_includes: Vec<String> = Vec::new();
    let mut force_excludes: Vec<String> = Vec::new();
    for pattern in patterns {
        if let Some(rest) = pattern.strip_prefix('+') {
            force_includes.push(rest.to_string());
        } else if let Some(rest) = pattern.strip_prefix('-') {
            force_excludes.push(rest.to_string());
        } else if let Some(rest) = pattern.strip_prefix('!') {
            excludes.push(rest.to_string());
        } else {
            includes.push(pattern.clone());
        }
    }
    // Every glob is compiled once for the whole path list, not per candidate.
    let includes = compile_patterns(&includes);
    let excludes = compile_patterns(&excludes);

    let mut result: Vec<PathBuf> = if includes.is_empty() {
        all_paths.to_vec()
    } else {
        all_paths
            .iter()
            .filter(|path| {
                matches_any_compiled(&match_candidates(path, base_dir), &includes)
            })
            .cloned()
            .collect()
    };
    if !excludes.is_empty() {
        result.retain(|path| {
            !matches_any_compiled(&match_candidates(path, base_dir), &excludes)
        });
    }
    if !force_includes.is_empty() {
        for path in all_paths {
            if !result.contains(path) && matches_any_exact_pattern(path, &force_includes, base_dir)
            {
                result.push(path.clone());
            }
        }
    }
    if !force_excludes.is_empty() {
        result.retain(|path| !matches_any_exact_pattern(path, &force_excludes, base_dir));
    }
    result
}
