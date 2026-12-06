//! Locations and result shapes for the kernel's persisted user namespace,
//! which is revived when a session resumes. The kernel is otherwise spawned
//! fresh on resume, leaving the model believing it still has access to
//! variables/imports it defined earlier.
//!
//! Snapshotting is best-effort and per-variable: each top-level name is pickled
//! with `dill` independently, so a single unpicklable object (open file,
//! socket, GPU tensor, ...) is skipped and reported rather than aborting the
//! whole snapshot.
//!
//! Ported from `core/kernel/state-snapshot.ts`.

use std::path::{Path, PathBuf};

/// Default ceiling on a snapshot payload. Over-cap variables are skipped + reported.
pub const DEFAULT_SNAPSHOT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default ceiling for one serialized variable.
pub const DEFAULT_SNAPSHOT_MAX_VARIABLE_BYTES: u64 = 16 * 1024 * 1024;

const KERNEL_STATE_BASENAME: &str = "kernel-state";

/// One name that could not be serialized, with a short reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotSkip {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotResult {
    /// Top-level names successfully serialized into the payload.
    pub saved: Vec<String>,
    /// Names that could not be serialized, with a short reason.
    pub skipped: Vec<SnapshotSkip>,
    /// Oversized live variables removed by an explicit compaction snapshot.
    pub pruned: Option<Vec<String>>,
    /// Payload size on disk, in bytes.
    pub bytes: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreResult {
    /// Names successfully revived into the kernel namespace.
    pub restored: Vec<String>,
    /// Names present in the snapshot that failed to revive, with a short reason.
    pub failed: Vec<SnapshotSkip>,
    pub path: PathBuf,
}

/// Absolute path to the dill payload within a session's artifact directory.
pub fn snapshot_path_in(artifact_dir: impl AsRef<Path>) -> PathBuf {
    artifact_dir
        .as_ref()
        .join(format!("{KERNEL_STATE_BASENAME}.dill"))
}

/// Absolute path to the JSON manifest within a session's artifact directory.
pub fn manifest_path_in(artifact_dir: impl AsRef<Path>) -> PathBuf {
    artifact_dir
        .as_ref()
        .join(format!("{KERNEL_STATE_BASENAME}.json"))
}

/// Directory holding the per-message namespace snapshots a rewind/fork restores
/// from: one sub-directory per turn-start entry id, each a `snapshot_path_in`/
/// `manifest_path_in` pair. `None` when the session has no artifact directory
/// (ephemeral sessions never rewind a kernel namespace).
pub fn rewind_snapshot_dir_in(artifact_dir: impl AsRef<Path>, entry_id: &str) -> Option<PathBuf> {
    // Entry ids are filesystem-safe (uuid simple / v7); reject anything that
    // could escape the rewind root rather than sanitizing silently.
    if entry_id.is_empty()
        || entry_id == "."
        || entry_id == ".."
        || entry_id.contains('/')
        || entry_id.contains('\\')
    {
        return None;
    }
    Some(
        artifact_dir
            .as_ref()
            .join("rewind-snapshots")
            .join(entry_id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_match_ts_layout() {
        assert_eq!(
            snapshot_path_in("/tmp/art"),
            PathBuf::from("/tmp/art/kernel-state.dill")
        );
        assert_eq!(
            manifest_path_in("/tmp/art"),
            PathBuf::from("/tmp/art/kernel-state.json")
        );
    }

    #[test]
    fn rewind_snapshot_dir_rejects_escape_ids() {
        // A rewind target id keys a directory: anything that could climb out of
        // the rewind root must be refused, not sanitized into a surprise path.
        for bad in ["", ".", "..", "a/b", "a\\b"] {
            assert!(
                rewind_snapshot_dir_in("/tmp/art", bad).is_none(),
                "{bad:?} must be rejected"
            );
        }
        assert_eq!(
            rewind_snapshot_dir_in("/tmp/art", "e4"),
            Some(PathBuf::from("/tmp/art/rewind-snapshots/e4"))
        );
    }
}
