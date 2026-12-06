//! See the parent `tests` module for the shared fixtures.
use super::*;

#[test]
fn windows_executable_candidates_default_order() {
    // No PATHEXT: the TS default extension order, deduped against the
    // bare name.
    assert_eq!(
        windows_executable_candidates("uv", None),
        vec![
            "uv".to_string(),
            "uv.COM".into(),
            "uv.EXE".into(),
            "uv.BAT".into(),
            "uv.CMD".into()
        ]
    );
}

#[test]
fn windows_executable_candidates_follows_pathext_order() {
    // Supported extensions keep PATHEXT's order; unsupported ones drop.
    assert_eq!(
        windows_executable_candidates("uv", Some(".FOO;.EXE;.BAT")),
        vec!["uv".to_string(), "uv.exe".into(), "uv.bat".into()]
    );
}

#[test]
fn windows_executable_candidates_skips_suffix_and_duplicates() {
    // A name that already ends in a default extension is used bare.
    assert_eq!(
        windows_executable_candidates("uv.exe", Some(".EXE;.BAT")),
        vec!["uv.exe".to_string()]
    );
    // A candidate equal to the bare name (case-insensitively) never
    // repeats.
    assert_eq!(
        windows_executable_candidates("node", Some("")),
        vec![
            "node".to_string(),
            "node.COM".into(),
            "node.EXE".into(),
            "node.BAT".into(),
            "node.CMD".into()
        ]
    );
}
