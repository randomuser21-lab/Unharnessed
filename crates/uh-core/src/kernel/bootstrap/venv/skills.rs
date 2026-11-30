//! The python-skill manifest concern (moved with its concern): the recorded
//! skill shape, the pyproject parsing, and the normalization that
//! deduplicates and resolves sibling-local dependencies.

use super::{Digest, KernelPythonSkill, Path};

/// One normalized skill as recorded in the bootstrap version file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct BootstrapPythonSkill {
    pub(super) import_name: String,
    pub(super) package_path: String,
    pub(super) pyproject_path: String,
    pub(super) pyproject_hash: String,
}

fn read_file_content_hash(path: &Path) -> Result<String, std::io::Error> {
    let bytes = std::fs::read(path)?;
    Ok(format!("sha256:{:x}", sha2::Sha256::digest(&bytes)))
}

/// A read failure must never produce a hash that compares equal to a
/// previously recorded one: the install gate (venv.rs and version.rs) uses
/// plain hash equality to decide whether an editable install is stale. A
/// stable sentinel would make a changed-but-unreadable pyproject look
/// unchanged and keep a stale install alive, and would also conflate two
/// unrelated unreadable files. Every observation is therefore unique, which
/// marks the skill as "changed/unknown" and forces a rebuild attempt.
fn unreadable_file_hash(path: &Path, error: &std::io::Error) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("unreadable:{nanos}:{sequence}:{}:{error}", path.display())
}

pub(super) fn file_content_hash(path: &Path) -> String {
    match read_file_content_hash(path) {
        Ok(hash) => hash,
        Err(error) => unreadable_file_hash(path, &error),
    }
}

/// The portion of a TOML line before an inline `#` comment. A `#` inside a
/// single- or double-quoted string is data, not a comment (TOML double-quoted
/// strings also honour backslash escapes; literal single-quoted ones do not).
fn strip_inline_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some('"'), '\\') => escaped = true,
            (Some(open), current) if current == open => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            (None, '#') => return &line[..index],
            _ => {}
        }
    }
    line
}

fn read_toml_project_section(pyproject_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(pyproject_path).ok()?;
    let mut start = None;
    for (index, line) in text.lines().enumerate() {
        if strip_inline_comment(line).trim() == "[project]" {
            start = Some(index + 1);
            break;
        }
    }
    let start = start?;
    let mut section = String::new();
    for line in text.lines().skip(start) {
        let line = strip_inline_comment(line);
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            break;
        }
        section.push_str(line);
        section.push('\n');
    }
    Some(section)
}

pub(super) fn read_python_skill_project_name(skill: &BootstrapPythonSkill) -> String {
    let section = read_toml_project_section(Path::new(&skill.pyproject_path));
    let name = section.and_then(|text| {
        for line in text.lines() {
            let trimmed = strip_inline_comment(line).trim();
            if let Some(rest) = trimmed
                .strip_prefix("name")
                .and_then(|r| r.trim_start().strip_prefix('='))
            {
                let value = rest.trim().trim_matches(|c| c == '"' || c == '\'');
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
        None
    });
    name.unwrap_or_else(|| skill.import_name.replace('_', "-"))
}

fn parse_dependency_package_name(dependency: &str) -> Option<String> {
    let without_marker = dependency.split(';').next()?.trim();
    if without_marker.is_empty() {
        return None;
    }
    let name: String = without_marker
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .collect();
    if name.is_empty() {
        return None;
    }
    Some(name.replace('_', "-").to_lowercase())
}

/// Index of the first `]` outside quoted strings, or `None` when the array
/// continues on a later line.
fn dependency_array_end(text: &str) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (index, ch) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, ch) {
            (Some('"'), '\\') => escaped = true,
            (Some(open), current) if current == open => quote = None,
            (None, '"' | '\'') => quote = Some(ch),
            (None, ']') => return Some(index),
            _ => {}
        }
    }
    None
}

fn push_dependency_names(fragment: &str, dependencies: &mut Vec<String>) {
    for raw in fragment.split(',') {
        let candidate = raw.trim().trim_matches(|c| c == '"' || c == '\'');
        if candidate.is_empty() {
            continue;
        }
        if let Some(name) = parse_dependency_package_name(candidate) {
            dependencies.push(name);
        }
    }
}

/// Names in the `[project] dependencies` array, tolerating quotes/escapes,
/// inline comments, and both single-line and multiline array styles.
pub(super) fn read_python_skill_dependency_names(skill: &BootstrapPythonSkill) -> Vec<String> {
    let Some(section) = read_toml_project_section(Path::new(&skill.pyproject_path)) else {
        return Vec::new();
    };
    let mut dependencies = Vec::new();
    // Contents of an array whose closing `]` has not been seen yet. Keeping
    // this as owned text lets the same parser handle `dependencies = [a, b]`
    // and `dependencies = [\n a,\n b,\n]` without inventing deps from the
    // keys that follow the array.
    let mut pending: Option<String> = None;
    for line in section.lines() {
        let trimmed = strip_inline_comment(line).trim();
        if let Some(buffer) = pending.take() {
            let mut buffer = buffer;
            buffer.push(' ');
            buffer.push_str(trimmed);
            match dependency_array_end(&buffer) {
                Some(end) => push_dependency_names(&buffer[..end], &mut dependencies),
                None => pending = Some(buffer),
            }
            continue;
        }
        let Some(rest) = trimmed
            .strip_prefix("dependencies")
            .and_then(|rest| rest.trim_start().strip_prefix('='))
        else {
            continue;
        };
        let Some(bracket) = rest.find('[') else {
            continue;
        };
        let after = rest[bracket + 1..].trim_start();
        match dependency_array_end(after) {
            Some(end) => push_dependency_names(&after[..end], &mut dependencies),
            None => pending = Some(after.to_string()),
        }
    }
    if let Some(buffer) = pending {
        push_dependency_names(&buffer, &mut dependencies);
    }
    dependencies
}

pub(crate) fn to_bootstrap_skill(skill: &KernelPythonSkill) -> BootstrapPythonSkill {
    BootstrapPythonSkill {
        import_name: skill.import_name.clone(),
        package_path: skill.package_path.to_string_lossy().to_string(),
        pyproject_path: skill.pyproject_path.to_string_lossy().to_string(),
        pyproject_hash: file_content_hash(&skill.pyproject_path),
    }
}

/// Deduplicate skills (by importName + packagePath), resolve sibling-local
/// dependencies, and sort deterministically — matching `normalizePythonSkills`.
pub(crate) fn normalize_python_skills(
    python_skills: &[KernelPythonSkill],
) -> Vec<BootstrapPythonSkill> {
    /// `resolving` is the active recursion stack. A key already on it closes
    /// a cycle (including a skill depending on itself), so we warn and skip
    /// that edge instead of recursing until the stack overflows.
    fn add_skill(
        by_key: &mut Vec<(String, BootstrapPythonSkill)>,
        resolving: &mut Vec<String>,
        skill: BootstrapPythonSkill,
    ) {
        let key = format!("{}\u{0}{}", skill.import_name, skill.package_path);
        if by_key.iter().any(|(existing, _)| *existing == key) {
            return;
        }
        let label = format!("{} ({})", skill.import_name, skill.package_path);
        if let Some(start) = resolving.iter().position(|active| *active == label) {
            let cycle = resolving[start..].join(" -> ");
            tracing::warn!(
                event = "skill_error",
                "cyclic python-skill sibling dependency: {cycle} -> {label}; skipping"
            );
            return;
        }
        resolving.push(label);
        for dependency_name in read_python_skill_dependency_names(&skill) {
            if let Some(sibling) = resolve_sibling_python_skill_dependency(&skill, &dependency_name)
            {
                add_skill(by_key, resolving, sibling);
            }
        }
        resolving.pop();
        by_key.push((key, skill));
    }
    let mut by_key: Vec<(String, BootstrapPythonSkill)> = Vec::new();
    let mut resolving: Vec<String> = Vec::new();
    for skill in python_skills {
        add_skill(&mut by_key, &mut resolving, to_bootstrap_skill(skill));
    }
    let mut skills: Vec<BootstrapPythonSkill> = by_key.into_iter().map(|(_, s)| s).collect();
    skills.sort_by(|a, b| {
        a.package_path
            .cmp(&b.package_path)
            .then(a.import_name.cmp(&b.import_name))
    });
    skills
}

fn resolve_sibling_python_skill_dependency(
    skill: &BootstrapPythonSkill,
    dependency_name: &str,
) -> Option<BootstrapPythonSkill> {
    let siblings_dir = Path::new(&skill.package_path).parent()?;
    let entries = std::fs::read_dir(siblings_dir).ok()?;
    let mut matches: Vec<BootstrapPythonSkill> = Vec::new();
    for entry in entries {
        // One transiently unreadable or removed entry must not hide a valid
        // sibling: report it and keep scanning.
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(
                    event = "skill_error",
                    "skipping unreadable sibling entry in {}: {error}",
                    siblings_dir.display()
                );
                continue;
            }
        };
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(error) => {
                tracing::warn!(
                    event = "skill_error",
                    "skipping sibling entry with unreadable type in {}: {error}",
                    siblings_dir.display()
                );
                continue;
            }
        };
        if !file_type.is_dir() {
            continue;
        }
        let package_path = entry.path();
        let pyproject_path = package_path.join("pyproject.toml");
        if !pyproject_path.exists() {
            continue;
        }
        let candidate = BootstrapPythonSkill {
            import_name: entry.file_name().to_string_lossy().replace('-', "_"),
            package_path: package_path.to_string_lossy().to_string(),
            pyproject_path: pyproject_path.to_string_lossy().to_string(),
            pyproject_hash: file_content_hash(&pyproject_path),
        };
        if read_python_skill_project_name(&candidate)
            .replace('_', "-")
            .to_lowercase()
            == dependency_name
        {
            matches.push(candidate);
        }
    }
    // `read_dir` order is filesystem-dependent; when two sibling dirs claim
    // the same normalized project name, always pick the same one.
    matches.sort_by(|a, b| a.package_path.cmp(&b.package_path));
    matches.into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn write_skill(root: &std::path::Path, dir_name: &str, contents: &str) -> KernelPythonSkill {
        let package_path = root.join(dir_name);
        std::fs::create_dir_all(&package_path).unwrap();
        let pyproject_path = package_path.join("pyproject.toml");
        std::fs::write(&pyproject_path, contents).unwrap();
        KernelPythonSkill {
            name: dir_name.to_string(),
            import_name: dir_name.replace('-', "_"),
            package_path,
            pyproject_path,
        }
    }

    #[test]
    fn single_line_dependencies_and_inline_comments_parse() {
        let dir = tempfile::tempdir().unwrap();
        let skill = write_skill(
            dir.path(),
            "edit",
            "[project] # the main table\n\
             name = 'edit' # the edit skill\n\
             dependencies = [\"requests>=2\", 'yaml; python_version > \"3\"'] # runtime\n\
             version = '1.0'\n\
             [other]\n\
             key = 1\n",
        );
        let recorded = to_bootstrap_skill(&skill);
        assert_eq!(read_python_skill_project_name(&recorded), "edit");
        assert_eq!(
            read_python_skill_dependency_names(&recorded),
            vec!["requests", "yaml"]
        );
    }

    #[test]
    fn self_dependency_does_not_recurse() {
        let dir = tempfile::tempdir().unwrap();
        let skill = write_skill(
            dir.path(),
            "edit",
            "[project]\nname = 'edit'\ndependencies = ['edit']\n",
        );
        let skills = normalize_python_skills(&[skill]);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].import_name, "edit");
    }

    #[test]
    fn mutual_sibling_dependencies_terminate() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_skill(
            dir.path(),
            "a",
            "[project]\nname = 'a'\ndependencies = ['b']\n",
        );
        let b = write_skill(
            dir.path(),
            "b",
            "[project]\nname = 'b'\ndependencies = ['a']\n",
        );
        let skills = normalize_python_skills(&[a, b]);
        assert_eq!(skills.len(), 2);
        assert!(skills.iter().any(|skill| skill.import_name == "a"));
        assert!(skills.iter().any(|skill| skill.import_name == "b"));
    }

    #[test]
    fn duplicate_sibling_names_resolve_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let consumer = write_skill(
            dir.path(),
            "consumer",
            "[project]\nname = 'consumer'\ndependencies = ['dup']\n",
        );
        for name in ["z_dup", "a_dup"] {
            write_skill(dir.path(), name, "[project]\nname = 'dup'\n");
        }
        std::fs::write(dir.path().join("noise.txt"), "not a skill").unwrap();
        let resolved =
            resolve_sibling_python_skill_dependency(&to_bootstrap_skill(&consumer), "dup")
                .expect("a duplicate sibling should resolve");
        let expected: PathBuf = dir.path().join("a_dup");
        assert_eq!(Path::new(&resolved.package_path), expected.as_path());
    }

    #[test]
    fn unreadable_pyproject_hash_is_not_stable() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let first = file_content_hash(&missing);
        let second = file_content_hash(&missing);
        assert_ne!(first, "unreadable");
        assert_ne!(first, second);

        let readable = dir.path().join("pyproject.toml");
        std::fs::write(&readable, "[project]\nname = 'edit'\n").unwrap();
        assert_eq!(file_content_hash(&readable), file_content_hash(&readable));
    }
}
