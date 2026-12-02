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

/// Parse a pyproject.toml into a generic TOML value, or `None` when the file
/// is unreadable or is not valid TOML. Every caller treats `None` as "no
/// project metadata" and falls back to its default, matching the previous
/// best-effort line parser (which never failed, only found nothing).
fn read_pyproject_toml(skill: &BootstrapPythonSkill) -> Option<toml::Value> {
    let text = std::fs::read_to_string(Path::new(&skill.pyproject_path)).ok()?;
    text.parse::<toml::Value>().ok()
}

pub(super) fn read_python_skill_project_name(skill: &BootstrapPythonSkill) -> String {
    let name = read_pyproject_toml(skill)
        .and_then(|value| {
            value
                .get("project")
                .and_then(|project| project.get("name"))
                .and_then(toml::Value::as_str)
                .map(str::to_string)
        })
        .filter(|name| !name.is_empty());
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

/// Names in the `[project] dependencies` array. The `toml` crate already
/// handles quotes/escapes, inline comments, and both single-line and
/// multiline array styles, so each array element is one dependency string.
pub(super) fn read_python_skill_dependency_names(skill: &BootstrapPythonSkill) -> Vec<String> {
    let Some(value) = read_pyproject_toml(skill) else {
        return Vec::new();
    };
    let Some(dependencies) = value
        .get("project")
        .and_then(|project| project.get("dependencies"))
        .and_then(toml::Value::as_array)
    else {
        return Vec::new();
    };
    dependencies
        .iter()
        .filter_map(toml::Value::as_str)
        .filter_map(parse_dependency_package_name)
        .collect()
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
