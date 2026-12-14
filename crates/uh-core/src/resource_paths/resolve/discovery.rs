//! Filesystem collectors for resource discovery: recursive file collection
//! under `.gitignore`/`.ignore`/`.fdignore` rules, skill-entry scanning with
//! the `SKILL.md` stopping rule, prompt auto-discovery, and the
//! `.agents/skills` ancestor scan.

use std::path::{Path, PathBuf};

use globset::GlobBuilder;

use super::super::source::path_relative;

/// Ignore-file names consulted during resource discovery.
const IGNORE_FILE_NAMES: [&str; 3] = [".gitignore", ".ignore", ".fdignore"];

/// Maximum directory nesting explored during discovery. Guards against
/// unbounded recursion (e.g. a symlink cycle, or a symlink to `/`) causing a
/// stack overflow or a whole-filesystem walk.
const MAX_DISCOVERY_DEPTH: usize = 64;

/// Canonicalize `path`, falling back to the path itself when it cannot be
/// read (an unreadable entry is never descended into anyway).
fn canonical_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The ancestor stack a walk seeds with: the canonical root and every
/// ancestor of it. Seeding the ancestors too (not just the root) means a
/// symlink pointing at `/`, the parent, or any higher directory is already
/// an ancestor and is skipped instead of re-walking the filesystem from
/// there; a symlink to a sibling directory outside the root is not an
/// ancestor and still resolves (the shared-resources case).
fn seed_ancestors(root: &Path) -> Vec<PathBuf> {
    let mut ancestors = Vec::new();
    let mut current = Some(canonical_or_self(root));
    while let Some(dir) = current {
        let parent = dir.parent().map(Path::to_path_buf);
        ancestors.push(dir);
        current = parent;
    }
    ancestors
}

/// The canonical path to descend into, or `None` when the descent must be
/// cut: at/ past the depth bound, or back onto an ancestor directory (a
/// symlink cycle).
fn descend_guard(path: &Path, depth: usize, ancestors: &[PathBuf]) -> Option<PathBuf> {
    if depth >= MAX_DISCOVERY_DEPTH {
        return None;
    }
    let canonical = canonical_or_self(path);
    if ancestors.contains(&canonical) {
        return None;
    }
    Some(canonical)
}

/// Skill discovery styles: `pi` reads root markdown skills in addition to
/// `SKILL.md` packages; `agents` only reads `SKILL.md` packages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkillDiscoveryMode {
    Pi,
    Agents,
}

/// One directory entry: name, path, and whether it is a symlink (classified
/// through the target, matching the TS `statSync`-after-readdir flow).
struct DirEntry {
    name: String,
    path: PathBuf,
}

fn read_entries_sorted(dir: &Path) -> Vec<DirEntry> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<DirEntry> = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| DirEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path(),
        })
        .collect();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    entries
}

/// Follow symlinks: classify an entry as (`is_dir`, `is_file`); unreadable
/// symlinks classify as nothing.
fn classify(path: &Path) -> (bool, bool) {
    match std::fs::metadata(path) {
        Ok(meta) => (meta.is_dir(), meta.is_file()),
        Err(_) => (false, false),
    }
}

fn is_node_modules(name: &str, skip_node_modules: bool) -> bool {
    skip_node_modules && name == "node_modules"
}

/// One parsed ignore-file rule.
struct IgnoreRule {
    glob: Option<globset::GlobMatcher>,
    anchored: bool,
    negated: bool,
    dir_only: bool,
}

/// Ordered gitignore-style rule set, added incrementally as the walk enters
/// nested directories (patterns from nested files are prefixed with their
/// directory, so a single root-relative matcher stays correct).
pub(crate) struct IgnoreMatcher {
    rules: Vec<IgnoreRule>,
}

impl IgnoreMatcher {
    pub(crate) fn new() -> Self {
        Self { rules: Vec::new() }
    }

    /// Add the ignore-file rules found in `dir` (relative to `root`).
    pub(crate) fn add_rules(&mut self, dir: &Path, root: &Path) {
        let relative_dir = path_relative(root, dir);
        let prefix = if relative_dir.is_empty() {
            String::new()
        } else {
            format!("{relative_dir}/")
        };
        for filename in IGNORE_FILE_NAMES {
            let Ok(content) = std::fs::read_to_string(dir.join(filename)) else {
                continue;
            };
            for line in content.split('\n').flat_map(|line| line.split('\r')) {
                if let Some(pattern) = prefix_ignore_pattern(line, &prefix) {
                    self.add_pattern(&pattern);
                }
            }
        }
    }

    fn add_pattern(&mut self, line: &str) {
        let mut pattern = line;
        let negated = pattern.starts_with('!');
        if negated {
            pattern = &pattern[1..];
        }
        let dir_only = pattern.ends_with('/');
        if dir_only {
            pattern = pattern.strip_suffix('/').unwrap_or(pattern);
        }
        let anchored = pattern.contains('/');
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(true)
            .build()
            .map(|glob| glob.compile_matcher())
            .ok();
        self.rules.push(IgnoreRule {
            glob,
            anchored,
            negated,
            dir_only,
        });
    }

    /// True when the root-relative path is ignored. Dirs pass `is_dir` true
    /// (the TS side passes trailing-slash paths).
    pub(crate) fn ignores(&self, rel_path: &str, is_dir: bool) -> bool {
        let path = rel_path.strip_suffix('/').unwrap_or(rel_path);
        let segments: Vec<&str> = path.split('/').collect();
        for rule in self.rules.iter().rev() {
            let Some(matcher) = rule.glob.as_ref() else {
                continue;
            };
            if rule.dir_only && !is_dir {
                continue;
            }
            let path_matched = if rule.anchored {
                matcher.is_match(path)
            } else {
                // Unanchored patterns match at any depth.
                segments
                    .iter()
                    .enumerate()
                    .any(|(index, _)| matcher.is_match(segments[index..].join("/")))
            };
            if path_matched {
                return !rule.negated;
            }
        }
        false
    }
}

/// Prepare one ignore-file line for the root-relative matcher: comments drop,
/// `!`/`\!` negation/escape prefixes and leading `/` anchors normalize, and
/// nested-directory patterns get their directory prefix. Returns the
/// negation-prefixed pattern (or `None` for blank/comment lines).
fn prefix_ignore_pattern(line: &str, prefix: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('#') && !trimmed.starts_with("\\#") {
        return None;
    }

    let mut pattern = line;
    let mut negated = false;
    if let Some(rest) = pattern.strip_prefix('!') {
        negated = true;
        pattern = rest;
    } else if let Some(rest) = pattern.strip_prefix("\\!") {
        pattern = rest;
    }
    if let Some(rest) = pattern.strip_prefix('/') {
        pattern = rest;
    }

    let prefixed = if prefix.is_empty() {
        pattern.to_string()
    } else {
        format!("{prefix}{pattern}")
    };
    if negated {
        Some(format!("!{prefixed}"))
    } else {
        Some(prefixed)
    }
}

/// File-name suffixes recognized per resource type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileKind {
    Markdown,
}

/// Lowercase file-name extension test (a bare `.md` name has no extension and
/// does not match).
fn extension_is(name: &str, wanted: &[&str]) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| wanted.contains(&ext))
}

impl FileKind {
    fn matches(self, name: &str) -> bool {
        match self {
            FileKind::Markdown => extension_is(name, &["md"]),
        }
    }
}

/// Collect all files of a kind under `dir`, honoring ignore rules and
/// skipping dotfiles and `node_modules`.
pub(crate) fn collect_files(dir: &Path, kind: FileKind) -> Vec<PathBuf> {
    let mut matcher = IgnoreMatcher::new();
    let mut ancestors = seed_ancestors(dir);
    collect_files_inner(dir, kind, true, &mut matcher, dir, 0, &mut ancestors)
}

fn collect_files_inner(
    dir: &Path,
    kind: FileKind,
    skip_node_modules: bool,
    matcher: &mut IgnoreMatcher,
    root: &Path,
    depth: usize,
    ancestors: &mut Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if !dir.exists() {
        return files;
    }
    matcher.add_rules(dir, root);
    for entry in read_entries_sorted(dir) {
        if entry.name.starts_with('.') {
            continue;
        }
        if is_node_modules(&entry.name, skip_node_modules) {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(root, &entry.path);
        if matcher.ignores(&rel_path, is_dir) {
            continue;
        }
        if is_dir {
            let Some(canonical) = descend_guard(&entry.path, depth, ancestors) else {
                continue;
            };
            ancestors.push(canonical);
            files.extend(collect_files_inner(
                &entry.path,
                kind,
                skip_node_modules,
                matcher,
                root,
                depth + 1,
                ancestors,
            ));
            ancestors.pop();
        } else if is_file && kind.matches(&entry.name) {
            files.push(entry.path);
        }
    }
    files
}

/// Scan one directory level for skill entries: a `SKILL.md` file present in
/// the directory stops the scan there.
pub(crate) fn collect_skill_entries(dir: &Path, mode: SkillDiscoveryMode) -> Vec<PathBuf> {
    let mut matcher = IgnoreMatcher::new();
    let mut ancestors = seed_ancestors(dir);
    collect_skill_entries_inner(dir, mode, &mut matcher, dir, 0, &mut ancestors)
}

fn collect_skill_entries_inner(
    dir: &Path,
    mode: SkillDiscoveryMode,
    matcher: &mut IgnoreMatcher,
    root: &Path,
    depth: usize,
    ancestors: &mut Vec<PathBuf>,
) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return entries;
    }
    matcher.add_rules(dir, root);
    let dir_entries = read_entries_sorted(dir);

    for entry in &dir_entries {
        if entry.name != "SKILL.md" {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(root, &entry.path);
        if !is_dir && is_file && !matcher.ignores(&rel_path, false) {
            entries.push(entry.path.clone());
            return entries;
        }
    }

    for entry in dir_entries {
        if entry.name.starts_with('.') || is_node_modules(&entry.name, true) {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(root, &entry.path);
        // Root markdown skills apply only in `pi` mode at the scan root.
        if mode == SkillDiscoveryMode::Pi
            && dir == root
            && !is_dir
            && is_file
            && extension_is(&entry.name, &["md"])
            && !matcher.ignores(&rel_path, false)
        {
            entries.push(entry.path.clone());
            continue;
        }
        if !is_dir {
            continue;
        }
        if matcher.ignores(&rel_path, true) {
            continue;
        }
        let Some(canonical) = descend_guard(&entry.path, depth, ancestors) else {
            continue;
        };
        ancestors.push(canonical);
        entries.extend(collect_skill_entries_inner(
            &entry.path,
            mode,
            matcher,
            root,
            depth + 1,
            ancestors,
        ));
        ancestors.pop();
    }
    entries
}

/// Auto-discovery of top-level `.md` prompt files (no recursion).
pub(crate) fn collect_auto_prompt_entries(dir: &Path) -> Vec<PathBuf> {
    collect_top_level_files(dir, FileKind::Markdown)
}

fn collect_top_level_files(dir: &Path, kind: FileKind) -> Vec<PathBuf> {
    let mut entries = Vec::new();
    if !dir.exists() {
        return entries;
    }
    let mut matcher = IgnoreMatcher::new();
    matcher.add_rules(dir, dir);
    for entry in read_entries_sorted(dir) {
        if entry.name.starts_with('.') || is_node_modules(&entry.name, true) {
            continue;
        }
        let (is_dir, is_file) = classify(&entry.path);
        let rel_path = path_relative(dir, &entry.path);
        if matcher.ignores(&rel_path, is_dir) {
            continue;
        }
        if !is_dir && is_file && kind.matches(&entry.name) {
            entries.push(entry.path);
        }
    }
    entries
}

/// Collect resource files from a directory by kind: skills use the
/// skill-entry scanner, others recursive file collection.
pub(crate) fn collect_resource_files(
    dir: &Path,
    resource_type: super::ResourceType,
) -> Vec<PathBuf> {
    match resource_type {
        super::ResourceType::Skills => collect_skill_entries(dir, SkillDiscoveryMode::Pi),
        super::ResourceType::Prompts => collect_files(dir, FileKind::Markdown),
    }
}

/// Find the nearest ancestor containing a `.git` entry.
fn find_git_repo_root(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = start_dir.to_path_buf();
    loop {
        if dir.join(".git").exists() {
            return Some(dir);
        }
        let parent = dir.parent()?;
        if parent == dir {
            return None;
        }
        dir = parent.to_path_buf();
    }
}

/// Every ancestor's `.agents/skills` directory from the start dir up to the
/// git repo root (or the filesystem root outside a repo), nearest first.
pub(crate) fn collect_ancestor_agents_skill_dirs(start_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let git_root = find_git_repo_root(start_dir);
    let mut dir = start_dir.to_path_buf();
    loop {
        dirs.push(dir.join(".agents").join("skills"));
        if git_root.as_deref() == Some(dir.as_path()) {
            break;
        }
        let Some(parent) = dir.parent() else {
            break;
        };
        if parent == dir {
            break;
        }
        dir = parent.to_path_buf();
    }
    dirs
}
