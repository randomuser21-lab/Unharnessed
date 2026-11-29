//! File permission policy.
//!
//! Unix: owner-only mode bits (0o600 files, 0o700 dirs). Windows: NTFS ACLs
//! govern access - new files inherit ACLs from their parent directory, so the
//! restriction helpers are documented no-ops there.

use std::fs::OpenOptions;
use std::path::Path;

/// Owner-only file mode (Unix).
pub const PRIVATE_FILE_MODE: u32 = 0o600;
/// Owner-only directory mode (Unix).
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// Make a file owner-readable/writable only (`chmod 0o600`). Best-effort:
/// callers decide whether a failure is fatal.
///
/// # Errors
///
/// Returns the underlying I/O error when the permission change fails.
#[cfg(unix)]
pub fn restrict_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))
}

/// Windows arm of [`restrict_file`]: inherited ACLs carry the access
/// decision, so the restriction is a no-op.
///
/// # Errors
///
/// Does not error: inherited ACLs apply; see the ACL note above.
#[cfg(not(unix))]
pub fn restrict_file(_path: &Path) -> std::io::Result<()> {
    // Windows: inherited ACLs apply; see the ACL note above.
    Ok(())
}

/// Make a directory owner-accessible only (`chmod 0o700`).
///
/// # Errors
///
/// Returns the underlying I/O error when the permission change fails.
#[cfg(unix)]
pub fn restrict_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE))
}

/// Windows arm of [`restrict_dir`]: inherited ACLs carry the access
/// decision, so the restriction is a no-op.
///
/// # Errors
///
/// Does not error: inherited ACLs apply; see the ACL note above.
#[cfg(not(unix))]
pub fn restrict_dir(_path: &Path) -> std::io::Result<()> {
    // Windows: inherited ACLs apply; see the ACL note above.
    Ok(())
}

/// Set the private mode on files created through these options.
#[cfg(unix)]
pub fn set_private_mode(options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    options.mode(PRIVATE_FILE_MODE);
}

#[cfg(not(unix))]
pub fn set_private_mode(_options: &mut OpenOptions) {
    // Windows: inherited ACLs apply; see the ACL note above.
}

/// The file's mode bits (`mode & 0o777`); None where mode bits do not exist.
#[cfg(unix)]
#[must_use]
pub fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
pub fn file_mode(_path: &Path) -> Option<u32> {
    None
}

/// True when the path is an executable file (any execute bit on Unix).
#[cfg(unix)]
#[must_use]
pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// True when the current process may read and write the file (access(2)
/// semantics: real/effective uid checks, not just the file mode).
#[cfg(unix)]
#[must_use]
pub fn is_readable_writable(path: &Path) -> bool {
    nix::unistd::access(
        path,
        nix::unistd::AccessFlags::R_OK | nix::unistd::AccessFlags::W_OK,
    )
    .is_ok()
}

#[cfg(not(unix))]
pub fn is_readable_writable(path: &Path) -> bool {
    // Windows: a create-open probe is the equivalent permission test.
    OpenOptions::new().read(true).write(true).open(path).is_ok()
}

/// Whether the calling process is in the file's group (effective gid or one
/// of its supplementary groups). Apple targets do not expose `getgroups`
/// through nix, so there the effective gid is the only available check.
#[cfg(all(unix, not(target_vendor = "apple")))]
fn in_file_group(gid: nix::unistd::Gid) -> bool {
    nix::unistd::Gid::effective() == gid
        || nix::unistd::getgroups().is_ok_and(|groups| groups.contains(&gid))
}

#[cfg(all(unix, target_vendor = "apple"))]
fn in_file_group(gid: nix::unistd::Gid) -> bool {
    nix::unistd::Gid::effective() == gid
}

/// True when the current user may read the file, mirroring Node
/// `fs.access(path, R_OK)` error-code semantics used by the edit preview.
///
/// The permission bits are selected from the *caller's* identity, not the
/// file owner's: owner bits when the effective uid owns the file, group bits
/// when the caller is in the file's group, and the world bit (which applies
/// to everyone). On other platforms the equivalent is a read-open probe.
///
/// # Errors
///
/// Returns the metadata I/O error, or an EACCES error when the permission
/// bits deny a read for the effective user.
#[cfg(unix)]
pub fn is_readable(path: &Path) -> Result<(), std::io::Error> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let metadata = std::fs::metadata(path)?;
    let mode = metadata.permissions().mode();
    // `Uid::effective()` is geteuid(2): the caller's identity. Comparing the
    // file's owner uid to itself would make the owner bits a tautology and
    // silently drop the group class.
    let euid = nix::unistd::Uid::effective();
    let readable = (euid.as_raw() == metadata.uid() && (mode & 0o400) != 0)
        || (in_file_group(nix::unistd::Gid::from_raw(metadata.gid())) && (mode & 0o040) != 0)
        || (mode & 0o004) != 0;
    if readable {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(13))
    }
}

/// Windows arm of [`is_readable`]: a read open probe is the equivalent
/// permission test.
///
/// # Errors
///
/// Returns the open error when the file cannot be opened for reading
/// (permission denied or missing).
#[cfg(not(unix))]
pub fn is_readable(path: &Path) -> Result<(), std::io::Error> {
    // Windows: a read open probe is the equivalent permission test.
    std::fs::File::open(path).map(|_| ())
}

/// Set the private mode on an already-open file (`fchmod`): exact bits despite
/// the umask, and tightens a pre-existing loose file. Callers decide whether a
/// failure is fatal.
///
/// # Errors
///
/// Returns the underlying I/O error when the permission bits cannot be set.
#[cfg(unix)]
pub fn restrict_open_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))
}

/// Windows arm of [`restrict_open_file`]: inherited ACLs carry the
/// access decision, so the restriction is a no-op.
///
/// # Errors
///
/// Does not error: inherited ACLs apply; see the ACL note above.
#[cfg(not(unix))]
pub fn restrict_open_file(_file: &std::fs::File) -> std::io::Result<()> {
    // Windows: inherited ACLs apply; see the ACL note above.
    Ok(())
}

/// Create directories recursively with the private dir mode on platforms with
/// mode bits; existing directories are left untouched (mkdir semantics).
///
/// # Errors
///
/// Returns the underlying I/O error when a directory cannot be created.
#[cfg(unix)]
pub fn create_dir_all_private(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(PRIVATE_DIR_MODE)
        .recursive(true)
        .create(path)
}

/// Windows arm of [`create_dir_all_private`]: inherited ACLs carry the
/// access decision, so the directories are plain recursive creates.
///
/// # Errors
///
/// Returns the underlying I/O error when a directory cannot be created.
#[cfg(not(unix))]
pub fn create_dir_all_private(path: &Path) -> std::io::Result<()> {
    // Windows: inherited ACLs apply; see the ACL note above.
    std::fs::create_dir_all(path)
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// The probes a Windows runner must verify: the restriction helpers
    /// are no-ops (inherited ACLs) that never break access, and the
    /// readability checks are open probes.
    #[test]
    fn restriction_is_a_no_op_and_probes_match_open_semantics() {
        let dir = std::env::temp_dir().join(format!("uh-perms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("probe.txt");
        std::fs::write(&file, "x").expect("write");
        assert!(restrict_file(&file).is_ok());
        assert!(restrict_dir(&dir).is_ok());
        assert!(is_readable_writable(&file));
        assert!(is_readable(&file).is_ok());
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}

#[cfg(all(test, unix))]
mod unix_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn temp_probe(mode: u32) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "uh-perms-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"x").expect("write probe");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
            .expect("chmod probe");
        path
    }

    #[test]
    fn euid_selects_owner_bits_and_world_bits_apply_to_everyone() {
        let owner_only = temp_probe(0o400);
        assert!(is_readable(&owner_only).is_ok());
        let world_readable = temp_probe(0o004);
        assert!(is_readable(&world_readable).is_ok());
        let denied = temp_probe(0o000);
        assert_eq!(is_readable(&denied).unwrap_err().raw_os_error(), Some(13));
        for path in [&owner_only, &world_readable, &denied] {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn foreign_owner_is_judged_by_group_and_other_bits() {
        if !nix::unistd::Uid::effective().is_root() {
            return; // chown to a foreign uid needs privileges
        }
        let other = nix::unistd::Uid::from_raw(1);
        let egid = nix::unistd::Gid::effective();

        let owner_only = temp_probe(0o400);
        nix::unistd::chown(&owner_only, Some(other), Some(egid)).expect("chown");
        assert_eq!(
            is_readable(&owner_only).unwrap_err().raw_os_error(),
            Some(13),
            "owner-only bits must not grant access to a different euid"
        );

        let group_readable = temp_probe(0o640);
        nix::unistd::chown(&group_readable, Some(other), Some(egid)).expect("chown");
        assert!(
            is_readable(&group_readable).is_ok(),
            "a group-readable file is accepted for a caller in that group"
        );

        for path in [&owner_only, &group_readable] {
            let _ = std::fs::remove_file(path);
        }
    }
}
