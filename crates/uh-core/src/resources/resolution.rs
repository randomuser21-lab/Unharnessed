//! Resource resolution wiring: the resolver collects the settings arrays,
//! auto-discovery, and bundled skills; the loader consumes the enabled paths
//! (skills and prompts join the session).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::resources::ResourceLoaderOptions;
use crate::settings::SettingsManager;

use crate::resource_paths::PathMetadata;
use crate::resource_paths::{
    MetadataSource, ResolvedPaths, ResolvedResource, ResourceResolver, ResourceResolverOptions,
};
use crate::skills::{
    SourceInfo as SkillSourceInfo, SourceOrigin as SkillSourceOrigin,
    SourceScope as SkillSourceScope,
};

/// Session-facing provenance for resolved paths, keyed by resolved path
/// (ordered: first entry wins, matching the TS metadata map).
pub(crate) type SourceInfoIndex = Vec<(String, SkillSourceInfo)>;

/// Build a session-facing provenance record from resolve metadata.
fn metadata_source_info(metadata: &PathMetadata, path: &Path) -> SkillSourceInfo {
    SkillSourceInfo {
        path: path.display().to_string(),
        source: metadata.source.source_label(),
        scope: match metadata.scope {
            crate::resource_paths::SourceScope::User => SkillSourceScope::User,
            crate::resource_paths::SourceScope::Project => SkillSourceScope::Project,
            crate::resource_paths::SourceScope::Temporary => SkillSourceScope::Temporary,
        },
        origin: match metadata.origin {
            crate::resource_paths::ResourceOrigin::Package => SkillSourceOrigin::Package,
            crate::resource_paths::ResourceOrigin::TopLevel => SkillSourceOrigin::TopLevel,
        },
        base_dir: metadata
            .base_dir
            .as_ref()
            .map(|dir| dir.display().to_string()),
    }
}

/// Record provenance for every resolved resource path (first wins).
pub(crate) fn index_source_infos(index: &mut SourceInfoIndex, resources: &[ResolvedResource]) {
    for resource in resources {
        let key = resource.path.display().to_string();
        if !index.iter().any(|(existing, _)| existing == &key) {
            index.push((
                key,
                metadata_source_info(&resource.metadata, &resource.path),
            ));
        }
    }
}

/// The resolved-path provenance of a loaded file: exact match, else the
/// nearest parent entry (a resource directory owns the files under it).
pub(crate) fn find_source_info(
    index: &SourceInfoIndex,
    file_path: &Path,
) -> Option<SkillSourceInfo> {
    let normalized = file_path.display().to_string();
    for (key, info) in index {
        if *key == normalized {
            return Some(SkillSourceInfo {
                path: normalized,
                ..info.clone()
            });
        }
    }
    for (key, info) in index {
        // Compare path components, not string bytes: a source rooted at
        // `/a/foo` must not claim `/a/foobar/x`.
        if Path::new(&normalized)
            .strip_prefix(Path::new(key))
            .is_ok_and(|rest| !rest.as_os_str().is_empty())
        {
            return Some(SkillSourceInfo {
                path: normalized,
                ..info.clone()
            });
        }
    }
    None
}

/// Auto-discovered and package skill resources that point at a directory
/// resolve to its `SKILL.md` when present.
pub(crate) fn map_skill_path(resource: &ResolvedResource) -> PathBuf {
    let is_mappable = resource.metadata.source == MetadataSource::Auto
        || resource.metadata.origin == crate::resource_paths::ResourceOrigin::Package;
    if !is_mappable {
        return resource.path.clone();
    }
    let Ok(meta) = std::fs::metadata(&resource.path) else {
        return resource.path.clone();
    };
    if !meta.is_dir() {
        return resource.path.clone();
    }
    let skill_file = resource.path.join("SKILL.md");
    if skill_file.exists() {
        return skill_file;
    }
    resource.path.clone()
}

/// Enabled paths of one resolved kind.
pub(crate) fn enabled_paths(resources: &[ResolvedResource]) -> Vec<PathBuf> {
    resources
        .iter()
        .filter(|resource| resource.enabled)
        .map(|resource| resource.path.clone())
        .collect()
}

/// Deduplicate by canonicalized path, preserving first-seen order.
pub(crate) fn merge_paths(primary: &[String], additional: &[String], cwd: &Path) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for entry in primary.iter().chain(additional) {
        let resolved = resolve_resource_path(entry, cwd);
        let canonical = crate::skills::loader::canonicalize_path(&resolved);
        if seen.insert(canonical) {
            merged.push(resolved.display().to_string());
        }
    }
    merged
}

/// Resolve a resource path: tilde expansion, then cwd-relative
/// absolutization.
fn resolve_resource_path(input: &str, cwd: &Path) -> PathBuf {
    let trimmed = input.trim();
    if trimmed == "~" {
        return home_dir();
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    if let Some(rest) = trimmed.strip_prefix('~') {
        return home_dir().join(rest);
    }
    if Path::new(trimmed).is_absolute() {
        return PathBuf::from(trimmed);
    }
    cwd.join(trimmed)
}

fn home_dir() -> PathBuf {
    uh_types::platform::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// The full resolve step of resource loading: the resolution,
/// returning the resolved paths, the enabled session paths (skills mapped
/// to `SKILL.md`), and the provenance index.
pub(crate) struct ResolutionOutput {
    pub resolved: ResolvedPaths,
    pub skill_paths: Vec<String>,
    pub prompt_paths: Vec<String>,
    pub source_infos: SourceInfoIndex,
}

fn as_strings(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.display().to_string())
        .collect()
}

pub(crate) fn resolve_session_resources(
    options: &ResourceLoaderOptions,
    settings: SettingsManager,
) -> ResolutionOutput {
    let manager = ResourceResolver::with_options(ResourceResolverOptions {
        cwd: options.cwd.clone(),
        agent_dir: options.agent_dir.clone(),
        settings,
        bundled_skills_dir: options.bundled_skills_dir.clone(),
        extra_builtin_skill_overrides: options.extra_builtin_skill_overrides.clone(),
    });
    let resolved = manager.resolve();

    let mut source_infos: SourceInfoIndex = Vec::new();
    index_source_infos(&mut source_infos, &resolved.skills);
    index_source_infos(&mut source_infos, &resolved.prompts);

    let enabled_prompts = as_strings(&enabled_paths(&resolved.prompts));
    let enabled_skills: Vec<String> = resolved
        .skills
        .iter()
        .filter(|resource| resource.enabled)
        .map(map_skill_path)
        .map(|path| path.display().to_string())
        .collect();

    let prompt_paths = if options.no_prompt_templates {
        merge_paths(&[], &options.additional_prompt_paths, &options.cwd)
    } else {
        merge_paths(
            &enabled_prompts,
            &options.additional_prompt_paths,
            &options.cwd,
        )
    };

    let skill_paths = if options.no_skills {
        merge_paths(&[], &options.additional_skill_paths, &options.cwd)
    } else {
        let primary = [options.additional_skill_paths.clone(), enabled_skills].concat();
        merge_paths(&primary, &[], &options.cwd)
    };

    ResolutionOutput {
        resolved,
        skill_paths,
        prompt_paths,
        source_infos,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(path: &str) -> SkillSourceInfo {
        SkillSourceInfo {
            path: path.to_owned(),
            source: "user".to_owned(),
            scope: SkillSourceScope::User,
            origin: SkillSourceOrigin::TopLevel,
            base_dir: None,
        }
    }

    #[test]
    fn source_info_parent_match_respects_path_components() {
        let root = "/skills/foo";
        let index: SourceInfoIndex = vec![(root.to_owned(), info(root))];

        assert_eq!(
            find_source_info(&index, Path::new(root)).map(|found| found.path),
            Some(root.to_owned())
        );
        assert_eq!(
            find_source_info(&index, Path::new("/skills/foo/SKILL.md")).map(|found| found.path),
            Some("/skills/foo/SKILL.md".to_owned())
        );
        assert!(find_source_info(&index, Path::new("/skills/foobar/SKILL.md")).is_none());
    }
}
