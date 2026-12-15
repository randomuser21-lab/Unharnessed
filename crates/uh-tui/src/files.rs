//! The session's folder as the `@` menu lists it: its files, less the ones
//! git ignores, listed with git. Outside a repository
//! the hidden ones are left out too.

use std::path::Path;

use ignore::WalkBuilder;

/// The files the `@` menu gets at most.
const LIMIT: usize = 20_000;

/// The files under `folder`, relative to it and `/`-separated, in order:
/// the first `LIMIT` of them in that order, so the ones offered are the
/// same whatever order the walk finds them in.
#[must_use]
pub(crate) fn list(folder: &Path) -> Vec<String> {
    let repository = folder.ancestors().any(|above| above.join(".git").exists());
    let walk = WalkBuilder::new(folder)
        .hidden(!repository)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();
    let mut files: Vec<String> = Vec::new();
    let mut told = false;
    for entry in walk {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                // A path the walk could not read is left out of the menu,
                // not of the log: the first only, lest a folder of them
                // speak over itself.
                if !told {
                    told = true;
                    tracing::warn!(
                        event = "tui_files_walk",
                        error = %error,
                        "a path in the session folder could not be listed"
                    );
                }
                continue;
            }
        };
        // A regular file, following a link: a folder's link, a pipe, a
        // broken link is offered as no file at all.
        if !entry.path().is_file() {
            continue;
        }
        let Ok(path) = entry.path().strip_prefix(folder) else {
            continue;
        };
        // A name that is no text shows as it can be written; the menu
        // holds names as text.
        let path: String = path
            .iter()
            .map(|part| part.to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        // A name that would drive the terminal, break the message's line,
        // or carry a tag of the harness into the menu is not offered: what
        // offers must name the file as it is.
        if path.is_empty() || path.contains(char::is_control) || *crate::acp::prose(&path) != path {
            continue;
        }
        files.push(path);
    }
    kept(files, LIMIT)
}

/// `files` in order, at most `limit` of them: sorted before the cap, so a
/// folder past the cap offers its first files in order rather than
/// whichever of them the walk happened to find first.
fn kept(mut files: Vec<String>, limit: usize) -> Vec<String> {
    files.sort();
    files.truncate(limit);
    files
}

#[cfg(test)]
mod tests {
    use super::{kept, list};

    // How the files offered could be the wrong ones: the walk's own order
    // capped before sorting, so a folder past the cap offers a haphazard
    // few of its files and never the same ones twice.
    #[test]
    fn the_cap_is_taken_after_the_order() {
        assert_eq!(
            kept(
                vec!["b.rs".to_string(), "a.rs".to_string(), "c.rs".to_string()],
                2
            ),
            ["a.rs", "b.rs"]
        );
        assert_eq!(
            kept(vec!["b.rs".to_string(), "a.rs".to_string()], 20_000),
            ["a.rs", "b.rs"]
        );
    }

    // How a folder could list wrong: a link to a folder or to nothing
    // offered as a file, a name that is no text passed over whole, a name
    // carrying a tag of the harness offered into the menu.
    #[test]
    fn the_folder_lists_its_files_and_no_other_things() {
        let folder = std::env::temp_dir().join(format!("uh-tui-files-{}", std::process::id()));
        let sub = folder.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(folder.join("b.rs"), "").unwrap();
        std::fs::write(sub.join("a.rs"), "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt as _;
            use std::os::unix::fs::symlink;
            symlink(&sub, folder.join("linkdir")).unwrap();
            symlink(folder.join("b.rs"), folder.join("alias.rs")).unwrap();
            symlink(folder.join("missing.rs"), folder.join("broken.rs")).unwrap();
            let bytes: Vec<u8> = b"bad"
                .iter()
                .copied()
                .chain([0xff])
                .chain(b".rs".iter().copied())
                .collect();
            std::fs::write(folder.join(std::ffi::OsString::from_vec(bytes)), "").unwrap();
        }
        let tag = format!("<{} tokens=\"1\" type=\"user\">m00001<{}>", "acp", "/acp");
        // The tag's closer holds a `/`: the tag stands across the path's
        // own separator, a folder named up to it and a file after it.
        let tagged = folder.join(format!("with{tag}tag.rs"));
        std::fs::create_dir_all(tagged.parent().unwrap()).unwrap();
        std::fs::write(&tagged, "").unwrap();
        let got = list(&folder);
        std::fs::remove_dir_all(&folder).unwrap();
        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(got, sorted, "in order");
        assert!(got.contains(&"b.rs".to_string()), "{got:?}");
        assert!(got.contains(&"sub/a.rs".to_string()), "{got:?}");
        assert!(
            got.contains(&"alias.rs".to_string()),
            "a file through a link: {got:?}"
        );
        assert!(!got.iter().any(|path| path.contains("linkdir")), "{got:?}");
        assert!(!got.iter().any(|path| path.contains("broken")), "{got:?}");
        assert!(
            got.contains(&"bad\u{fffd}.rs".to_string()),
            "a name that is no text, shown lossily: {got:?}"
        );
        assert!(
            !got.iter().any(|path| path.contains("acp")),
            "no tag in the menu: {got:?}"
        );
    }
}
