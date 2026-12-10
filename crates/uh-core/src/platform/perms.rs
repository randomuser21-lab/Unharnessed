//! File permission policy.
//!
//! Unix: owner-only mode bits (0o600 files, 0o700 dirs). Windows: NTFS ACLs
//! govern access. The restriction helpers replace the DACL with a single
//! owner ALLOW ace (full control; a directory ace is also inheritable and
//! the DACL is protected from its parent), instead of inheriting whatever
//! ACL the parent directory carries. `set_private_mode` cannot attach ACLs
//! through `std`'s `OpenOptions`, so on Windows it stays a creation hint
//! only: callers that need the guarantee call a restriction helper after
//! creating/opening the path (the auth storage does).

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

/// Windows arm of [`restrict_file`]: replace the DACL with a protected,
/// owner-only DACL (the object's owner gets full control, nobody else is
/// listed), instead of inheriting the parent directory's ACLs.
///
/// # Errors
///
/// Returns the underlying I/O error when the owner SID cannot be read or
/// the new DACL cannot be set (for example on a filesystem without ACLs);
/// callers decide whether a failure is fatal.
#[cfg(windows)]
pub fn restrict_file(path: &Path) -> std::io::Result<()> {
    win32::set_owner_only_dacl(path, false)
}

/// Other-platform arm of [`restrict_file`]: no ACL or mode-bit API, so the
/// restriction is a no-op.
///
/// # Errors
///
/// Does not error: there is no permission API to apply on this platform.
#[cfg(not(any(unix, windows)))]
pub fn restrict_file(_path: &Path) -> std::io::Result<()> {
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

/// Windows arm of [`restrict_dir`]: replace the DACL with a protected,
/// owner-only DACL whose ace also inherits to children, instead of
/// inheriting the parent directory's ACLs.
///
/// # Errors
///
/// Returns the underlying I/O error when the owner SID cannot be read or
/// the new DACL cannot be set (for example on a filesystem without ACLs);
/// callers decide whether a failure is fatal.
#[cfg(windows)]
pub fn restrict_dir(path: &Path) -> std::io::Result<()> {
    win32::set_owner_only_dacl(path, true)
}

/// Other-platform arm of [`restrict_dir`]: no ACL or mode-bit API, so the
/// restriction is a no-op.
///
/// # Errors
///
/// Does not error: there is no permission API to apply on this platform.
#[cfg(not(any(unix, windows)))]
pub fn restrict_dir(_path: &Path) -> std::io::Result<()> {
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
    // Windows: `std` OpenOptions carries no security attributes, so no
    // ACL can be attached at creation; callers needing the guarantee
    // restrict the path/`File` right after creating it (see module doc).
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

/// Windows arm of [`restrict_open_file`]: replace the open object's DACL
/// with a protected, owner-only DACL.
///
/// # Errors
///
/// Returns the underlying I/O error when the owner SID cannot be read or
/// the new DACL cannot be set (for example on a filesystem without ACLs);
/// callers decide whether a failure is fatal.
#[cfg(windows)]
pub fn restrict_open_file(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    win32::set_owner_only_dacl_handle(file.as_raw_handle() as *mut std::ffi::c_void, false)
}

/// Other-platform arm of [`restrict_open_file`]: no ACL or mode-bit API, so
/// the restriction is a no-op.
///
/// # Errors
///
/// Does not error: there is no permission API to apply on this platform.
#[cfg(not(any(unix, windows)))]
pub fn restrict_open_file(_file: &std::fs::File) -> std::io::Result<()> {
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

/// Non-Unix arm of [`create_dir_all_private`]: directories are plain
/// recursive creates (Windows ACLs are tightened afterwards by callers
/// going through [`restrict_dir`], not implicitly here).
///
/// # Errors
///
/// Returns the underlying I/O error when a directory cannot be created.
#[cfg(not(unix))]
pub fn create_dir_all_private(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)
}

/// The advapi32 owner-only-DACL surface, hand-declared (repo policy: pinned
/// constants/externs, no windows-sys dependency - the same approach as
/// `lock_dir`'s kernel32 surface). The DACL built here holds exactly one
/// ACCESS_ALLOWED ace for the object's current owner with full control,
/// so a file created under a permissive parent (often `Everyone` via
/// inheritance on a shared profile/temp directory) ends up readable and
/// writable only by its owner, like `0o600` on Unix.
#[cfg(windows)]
mod win32 {
    #![allow(non_snake_case)]

    use std::ffi::c_void;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    type Handle = *mut c_void;
    type Sid = *mut c_void;
    type Acl = *mut c_void;
    type SecurityDescriptor = *mut c_void;

    /// `winerror.h`: the Win32 calls below report success as a zero DWORD.
    const ERROR_SUCCESS: u32 = 0;
    /// `winnt.h` `SE_FILE_OBJECT`.
    const SE_FILE_OBJECT: u32 = 1;
    /// `winnt.h` `OWNER_SECURITY_INFORMATION`.
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    /// `winnt.h` `DACL_SECURITY_INFORMATION`.
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    /// `winnt.h` `SE_DACL_PROTECTED_SECURITY_INFORMATION`: the replacement
    /// DACL stands alone, a parent directory change cannot re-inherit
    /// permissive aces into it later.
    const DACL_PROTECTED_SECURITY_INFORMATION: u32 = DACL_SECURITY_INFORMATION | 0x0000_1000;
    /// `winnt.h` `ACL_REVISION`.
    const ACL_REVISION: u32 = 2;
    /// `winnt.h` `FILE_ALL_ACCESS`: standard rights plus every file-specific
    /// right, valid for files and directories alike.
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    /// `winnt.h` `OBJECT_INHERIT_ACE`.
    const OBJECT_INHERIT_ACE: u32 = 0x0000_0001;
    /// `winnt.h` `CONTAINER_INHERIT_ACE`.
    const CONTAINER_INHERIT_ACE: u32 = 0x0000_0002;
    /// `winnt.h` `ACL` header size (revision, sbz1, size, ace count, sbz2).
    const ACL_HEADER_SIZE: usize = 8;
    /// `winnt.h` `ACE_HEADER` (type, flags, size) plus the access mask; the
    /// variable-length SID follows these fixed bytes.
    const ACE_FIXED_SIZE: usize = 8;

    extern "system" {
        fn GetNamedSecurityInfoW(
            object_name: *const u16,
            object_type: u32,
            security_info: u32,
            owner: *mut Sid,
            group: *mut Sid,
            dacl: *mut Acl,
            sacl: *mut Acl,
            security_descriptor: *mut SecurityDescriptor,
        ) -> u32;
        fn GetSecurityInfo(
            handle: Handle,
            object_type: u32,
            security_info: u32,
            owner: *mut Sid,
            group: *mut Sid,
            dacl: *mut Acl,
            sacl: *mut Acl,
            security_descriptor: *mut SecurityDescriptor,
        ) -> u32;
        fn SetNamedSecurityInfoW(
            object_name: *const u16,
            object_type: u32,
            security_info: u32,
            owner: Sid,
            group: Sid,
            dacl: Acl,
            sacl: Acl,
        ) -> u32;
        fn SetSecurityInfo(
            handle: Handle,
            object_type: u32,
            security_info: u32,
            owner: Sid,
            group: Sid,
            dacl: Acl,
            sacl: Acl,
        ) -> u32;
        fn GetBinaryLengthSid(sid: Sid) -> u32;
        fn InitializeAcl(acl: Acl, acl_length: u32, acl_revision: u32) -> i32;
        fn AddAccessAllowedAceEx(
            acl: Acl,
            ace_revision: u32,
            ace_flags: u32,
            access_mask: u32,
            sid: Sid,
        ) -> i32;
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    /// A one-ace ACL buffer (DWORD-aligned words) allowing `owner` full
    /// control and nobody else; `inherit_to_children` adds the
    /// object/container inherit flags used for directories. The owner SID
    /// is copied into the ACL by Win32, so the caller may free the source
    /// security descriptor as soon as this returns.
    fn build_owner_only_acl(owner: Sid, inherit_to_children: bool) -> io::Result<Vec<u32>> {
        let sid_length = unsafe { GetBinaryLengthSid(owner) };
        if sid_length == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "object owner SID has zero length",
            ));
        }
        let bad_size = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "owner-only ACL size does not fit",
            )
        };
        let sid_length = usize::try_from(sid_length).map_err(|_| bad_size())?;
        let acl_size = ACL_HEADER_SIZE
            .checked_add(ACE_FIXED_SIZE)
            .and_then(|fixed| fixed.checked_add(sid_length))
            .ok_or_else(bad_size)?;
        let acl_size_u32 = u32::try_from(acl_size).map_err(|_| bad_size())?;
        let mut words = vec![0_u32; acl_size.div_ceil(size_of::<u32>())];
        let acl = words.as_mut_ptr().cast::<c_void>();
        let initialized = unsafe { InitializeAcl(acl, acl_size_u32, ACL_REVISION) };
        if initialized == 0 {
            return Err(io::Error::last_os_error());
        }
        let ace_flags = if inherit_to_children {
            OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
        } else {
            0
        };
        let added =
            unsafe { AddAccessAllowedAceEx(acl, ACL_REVISION, ace_flags, FILE_ALL_ACCESS, owner) };
        if added == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(words)
    }

    /// Replace `path`'s DACL with the protected owner-only DACL.
    pub(crate) fn set_owner_only_dacl(path: &Path, inherit_to_children: bool) -> io::Result<()> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut owner: Sid = std::ptr::null_mut();
        let mut security_descriptor: SecurityDescriptor = std::ptr::null_mut();
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut security_descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::last_os_error());
        }
        // The owner SID points into the retrieved security descriptor and
        // stays valid until it is freed below, on every path.
        let acl = if owner.is_null() {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "object owner SID is null",
            ))
        } else {
            build_owner_only_acl(owner, inherit_to_children)
        };
        unsafe {
            LocalFree(security_descriptor);
        }
        let mut words = acl?;
        let status = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_PROTECTED_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                words.as_mut_ptr().cast::<c_void>(),
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Replace the open object's DACL (through its handle) with the
    /// protected owner-only DACL.
    pub(crate) fn set_owner_only_dacl_handle(
        handle: Handle,
        inherit_to_children: bool,
    ) -> io::Result<()> {
        let mut owner: Sid = std::ptr::null_mut();
        let mut security_descriptor: SecurityDescriptor = std::ptr::null_mut();
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut security_descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::last_os_error());
        }
        // The owner SID points into the retrieved security descriptor and
        // stays valid until it is freed below, on every path.
        let acl = if owner.is_null() {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "object owner SID is null",
            ))
        } else {
            build_owner_only_acl(owner, inherit_to_children)
        };
        unsafe {
            LocalFree(security_descriptor);
        }
        let mut words = acl?;
        let status = unsafe {
            SetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                DACL_PROTECTED_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                words.as_mut_ptr().cast::<c_void>(),
                std::ptr::null_mut(),
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// The probes a Windows runner must verify: the restriction helpers
    /// install the owner-only DACL successfully and never break the
    /// owner's own access.
    #[test]
    fn restriction_keeps_owner_access() {
        let dir = std::env::temp_dir().join(format!("uh-perms-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("probe.txt");
        std::fs::write(&file, "x").expect("write");
        assert!(restrict_file(&file).is_ok());
        assert!(restrict_dir(&dir).is_ok());
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}
