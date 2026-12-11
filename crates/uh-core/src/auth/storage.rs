//! Auth storage backends: locked JSON file (0o600, atomic writes) and
//! in-memory (tests, embedded hosts). Port of the auth-storage backends.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use anyhow::{Context, Result};

use super::types::{AuthStorageData, ProviderId};

/// Locked read/modify/write over the auth document. `update` returns
/// `(result, next)`; `next: Some` writes it back atomically.
pub trait AuthStorageBackend: Send + Sync {
    /// The document's current content, exactly what [`Self::with_lock`]'s
    /// read arm would deliver, without a write-back channel. Implementations
    /// may serve a process-cached copy validated against the file as it
    /// stands; `FileAuthStorageBackend` does (the TS product keeps one
    /// `AuthStorage` per session and reads its in-memory snapshot, so its
    /// per-turn path takes no lock at all, while this port rebuilds the
    /// storage per call and would otherwise pay the full lock cycle each
    /// time). Writers must still go through [`Self::with_lock`], whose
    /// read-modify-write file protocol is untouched.
    ///
    /// # Errors
    ///
    /// Returns an error when preparing or locking the document fails, as
    /// `with_lock` would. An unreadable document is `Ok(None)`, not an
    /// error, matching `with_lock`'s best-effort read.
    fn read(&self) -> Result<Option<String>> {
        let mut content = None;
        self.with_lock(&mut |current| {
            content = current;
            Ok(((), None))
        })?;
        Ok(content)
    }

    /// # Errors
    ///
    /// Returns an error when the backend fails to acquire its lock, when
    /// the `update` callback fails, or when preparing or writing the auth
    /// document fails. Reading the current document is best-effort: an
    /// unreadable file reaches the callback as `None`, not an error.
    fn with_lock(
        &self,
        update: &mut dyn FnMut(Option<String>) -> Result<((), Option<String>)>,
    ) -> Result<()>;

    /// Held while one refresh of `provider`'s OAuth credential runs, from
    /// the re-read through the write, against the other processes on the
    /// same document (several agents share one `auth.json`): a refresh
    /// token is single-use, so a second agent must wait and read the new
    /// credential instead of spending the old token. `None` when the
    /// backend has no other process to fence (in memory).
    ///
    /// # Errors
    ///
    /// Returns an error when the lock cannot be had in time: the refresh
    /// must not go ahead, a peer may be spending the same token.
    fn hold_refresh(&self, _provider: &ProviderId) -> Result<Option<fs::File>> {
        Ok(None)
    }
}

use crate::platform::lock_dir::LockDir as LockGuard;

/// Staleness for the sync auth lock (TS proper-lockfile default: 10s).
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

pub struct FileAuthStorageBackend {
    auth_path: PathBuf,
}

impl FileAuthStorageBackend {
    pub fn new(auth_path: impl Into<PathBuf>) -> Self {
        FileAuthStorageBackend {
            auth_path: auth_path.into(),
        }
    }

    fn ensure_parent_dir(&self) -> Result<()> {
        if let Some(dir) = self.auth_path.parent() {
            if !dir.exists() {
                fs::create_dir_all(dir)?;
                crate::platform::perms::restrict_dir(dir)?;
            }
        }
        Ok(())
    }

    /// Exclusive create: a racing initializer must never replace saved
    /// credentials.
    fn ensure_file_exists(&self) -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        crate::platform::perms::set_private_mode(&mut options);
        match options.open(&self.auth_path) {
            Ok(mut file) => {
                // The TS initializer writes exactly "{}".
                use std::io::Write;
                let _ = file.write_all(b"{}");
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        // Owner-only from birth, whatever the parent directory inherited:
        // `set_private_mode` above is Unix-only, so on Windows a fresh file
        // (and on every platform a pre-existing loose one) is tightened
        // explicitly here - the created handle is dropped by now, so the
        // path restriction cannot race a sharing violation on Windows.
        // A failure fails closed: credentials must not sit under an ACL
        // this process could not verify or replace.
        crate::platform::perms::restrict_file(&self.auth_path)?;
        Ok(())
    }

    /// TS `acquireLockSyncWithRetry`: 10 attempts, 20ms apart, retrying only
    /// contention (ELOCKED); other errors fail fast.
    ///
    /// The retry sleep is deliberately synchronous (TS parity, accepted):
    /// the TS product's acquire is sync on its single thread, and an async
    /// acquisition here would need an async trait threaded through every
    /// sync caller for a worst case of 9 x 20ms. Same-process contention
    /// never reaches this retry - [`process_lock`] serializes it first -
    /// so the sleep only ever fires against another process's holder, and
    /// [`crate::platform::retry_sleep`] hands the runtime worker back on a
    /// multi-thread runtime instead of parking it. No sleep follows the
    /// final attempt: it would hold the process lock for a retry that
    /// never comes.
    fn acquire_lock(&self) -> Result<LockGuard> {
        let mut last_error: Option<std::io::Error> = None;
        for attempt in 1..=10 {
            match LockGuard::acquire(&self.auth_path, STALE_AFTER) {
                Ok(guard) => return Ok(guard),
                // Only lock contention retries; open failures fail fast.
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if last_error.is_none() {
                        last_error = Some(error);
                    }
                }
                Err(error) => return Err(error.into()),
            }
            if attempt < 10 {
                crate::platform::retry_sleep(std::time::Duration::from_millis(20));
            }
        }
        Err(anyhow::anyhow!(
            "Failed to acquire auth storage lock: {}",
            last_error.map_or_else(|| "busy".into(), |e| e.to_string())
        ))
    }
}

/// How long a refresh waits for another process's refresh of the same
/// provider: past every flow's token request bound (30 s at most), so only
/// a queue of slow peers or a stuck one makes it give up.
const REFRESH_WAIT: std::time::Duration = std::time::Duration::from_secs(45);

/// The file a provider's refresh lock is held on, next to the document.
fn refresh_lock_path(auth_path: &Path, provider: &ProviderId) -> PathBuf {
    let name: String = provider.as_str()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut path = auth_path.as_os_str().to_owned();
    path.push(format!(".refresh-{name}.lock"));
    PathBuf::from(path)
}

/// How many per-document process locks the registry retains before the
/// least recently used path is evicted: a long-lived process walking
/// many agent dirs must not grow the registry without bound.
const PROCESS_LOCKS_LIMIT: usize = 32;

/// The per-path process locks, in least-recently-used order (front is
/// oldest): `Weak` handles, so an entry whose holders have all dropped
/// their `Arc` is dead weight a later lookup prunes instead of a mutex
/// kept for the life of the process.
#[derive(Default)]
struct ProcessLocks {
    order: VecDeque<PathBuf>,
    map: HashMap<PathBuf, Weak<Mutex<()>>>,
}

impl ProcessLocks {
    fn get_or_insert(&mut self, path: &Path) -> Arc<Mutex<()>> {
        // Prune entries no caller holds any more, from both halves.
        self.map.retain(|_, lock| lock.upgrade().is_some());
        self.order.retain(|seen| self.map.contains_key(seen));
        if let Some(lock) = self.map.get(path).and_then(Weak::upgrade) {
            self.touch(path);
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        self.map.insert(path.to_path_buf(), Arc::downgrade(&lock));
        self.order.push_back(path.to_path_buf());
        while self.map.len() > PROCESS_LOCKS_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        lock
    }

    /// Mark `path` the newest, dropping the place it had.
    fn touch(&mut self, path: &Path) {
        if let Some(at) = self.order.iter().position(|seen| seen == path) {
            self.order.remove(at);
        }
        self.order.push_back(path.to_path_buf());
    }
}

/// Same-process serialization for one auth document.
///
/// The TS product runs its synchronous auth lock on a single thread, so two
/// `acquireLockSyncWithRetry` calls in one process can never contend: the
/// 10x20ms retry only ever fires against another process. The Rust engine
/// is threaded, and two threads racing the same document pay the full TS
/// retry sleep against each other (a fresh session's first turn resolves
/// its model while a concurrent read holds the lock). A process-local
/// mutex keyed by the document path serializes same-process callers for
/// the microseconds the small read/modify/write holds; the file protocol
/// and its retry semantics are untouched, so a foreign holder (another
/// process) still surfaces `WouldBlock` and still takes the 10x20ms
/// retry. The registry is bounded ([`PROCESS_LOCKS_LIMIT`] entries,
/// least-recently-used eviction, the session window cache's pattern):
/// it holds only a `Weak` per path, entries whose last holder dropped
/// are pruned on the next lookup, and evicting a still-held entry only
/// loses this same-process pre-serialization for that path (the next
/// caller mints a fresh mutex) - the file protocol above remains the
/// correctness mechanism.
///
/// The mutex is a leaf: the locked section performs only the document's
/// own filesystem operations and the caller's `update` callback, and no
/// callback re-enters `with_lock`. Poisoning cannot wedge later reads: the
/// file protocol is the correctness mechanism, so a poisoned mutex is
/// recovered instead of propagated.
fn process_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<ProcessLocks>> = OnceLock::new();
    let locks = LOCKS.get_or_init(|| Mutex::new(ProcessLocks::default()));
    locks
        .lock()
        .expect("auth process-lock registry")
        .get_or_insert(path)
}

/// The stat identity a cached read is validated against: device, inode,
/// mtime (nanoseconds), and length. Every writer the protocol knows either
/// replaces the document by atomic rename (a new inode) or rewrites it in
/// place (a new mtime), so a matching identity means the cached content is
/// byte-identical to what a locked read would return right now.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    // u64 inode on Unix; the 128-bit Windows file ID (volume serial in
    // `dev`) on Windows.
    ino: u128,
    mtime_sec: i64,
    mtime_nsec: i64,
    len: u64,
}

// The fallible non-Unix twin pins the Option shape across
// platforms - unwrapping only this arm would split the contract.
#[allow(clippy::unnecessary_wraps)]
#[cfg(unix)]
fn stat_identity(_path: &Path, metadata: &fs::Metadata) -> Option<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    Some(FileIdentity {
        dev: metadata.dev(),
        ino: u128::from(metadata.ino()),
        mtime_sec: metadata.mtime(),
        mtime_nsec: metadata.mtime_nsec(),
        len: metadata.len(),
    })
}

#[cfg(windows)]
fn stat_identity(path: &Path, metadata: &fs::Metadata) -> Option<FileIdentity> {
    let modified = metadata.modified().ok()?;
    let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    // The stable identity: volume serial + 128-bit file ID, the Windows
    // analogue of (dev, ino) - an atomic rename onto the path mints a
    // new file ID even when the replacement lands within the same
    // mtime tick at the same length. When the handle query is
    // unavailable the identity degrades to mtime+length alone, which
    // still catches every writer that rewrites in place.
    let (dev, ino) = win32::file_id(path).unwrap_or((0, 0));
    Some(FileIdentity {
        dev,
        ino,
        mtime_sec: since.as_secs() as i64,
        mtime_nsec: since.subsec_nanos() as i64,
        len: metadata.len(),
    })
}

/// The kernel32 file-ID surface (`GetFileInformationByHandleEx` with
/// `FileIdInfo`), hand-declared like the lock-dir probe (repo policy:
/// pinned constants/externs, no windows-sys dependency).
#[cfg(windows)]
mod win32 {
    #![allow(non_snake_case)]

    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    /// `winnt.h`: read-only attribute access, enough for the query.
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    /// `winnt.h` `FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE`:
    /// a concurrent atomic rename onto the path must not be blocked.
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    /// `winbase.h`: `OPEN_EXISTING`.
    const OPEN_EXISTING: u32 = 3;
    /// `winbase.h`: `CreateFileW` returns this (not null) on failure.
    const INVALID_HANDLE_VALUE: isize = -1;
    /// `FILE_INFO_BY_HANDLE_CLASS`: `FileIdInfo` (volume serial + a
    /// 128-bit file identifier that outlives renames of other files).
    const FILE_ID_INFO: u32 = 21;

    /// `FILE_FILE_ID_INFO`: `LARGE_INTEGER VolumeSerialNumber` followed
    /// by the 16-byte `FILE_ID_128`.
    #[repr(C)]
    struct FileIdInfo {
        volume_serial_number: i64,
        file_id: [u8; 16],
    }

    type Handle = *mut c_void;

    extern "system" {
        fn CreateFileW(
            filename: *const u16,
            desired_access: u32,
            share_mode: u32,
            security_attributes: *mut c_void,
            creation_disposition: u32,
            flags_and_attributes: u32,
            template_file: Handle,
        ) -> Handle;
        fn GetFileInformationByHandleEx(
            handle: Handle,
            info_class: u32,
            info_buffer: *mut c_void,
            info_buffer_size: u32,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// `(volume serial, file ID)` for the file at `path`, or `None` when
    /// the handle cannot be opened or the query fails (a filesystem
    /// without file IDs, a sharing violation) - the caller degrades to
    /// its mtime+length identity.
    pub(super) fn file_id(path: &Path) -> Option<(u64, u128)> {
        let info_size = u32::try_from(std::mem::size_of::<FileIdInfo>()).ok()?;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_ALL,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle as isize == INVALID_HANDLE_VALUE {
            return None;
        }
        let mut info = FileIdInfo {
            volume_serial_number: 0,
            file_id: [0; 16],
        };
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FILE_ID_INFO,
                (&mut info as *mut FileIdInfo).cast::<c_void>(),
                info_size,
            )
        };
        unsafe { CloseHandle(handle) };
        if ok == 0 {
            return None;
        }
        Some((
            u64::from_ne_bytes(info.volume_serial_number.to_ne_bytes()),
            u128::from_le_bytes(info.file_id),
        ))
    }
}

#[cfg(not(any(unix, windows)))]
fn stat_identity(_path: &Path, _metadata: &fs::Metadata) -> Option<FileIdentity> {
    None
}

/// One validated document read held in the process-wide read-through cache.
struct CachedRead {
    identity: FileIdentity,
    content: String,
}

/// Validated content per auth document, process-wide: the read-through
/// cache for [`FileAuthStorageBackend::read`], bounded to
/// [`READ_CACHE_LIMIT`] entries with least-recently-used eviction (the
/// same pattern as the process-lock registry above). A stat identity
/// that no longer matches simply misses and re-reads, so an evicted
/// entry costs one locked read, never correctness.
static READ_CACHE: OnceLock<Mutex<ReadCache>> = OnceLock::new();

/// How many validated documents the read-through cache retains.
const READ_CACHE_LIMIT: usize = 16;

/// The validated documents held in memory, in least-recently-used
/// order: the front is the oldest, the back the newest.
#[derive(Default)]
struct ReadCache {
    order: VecDeque<PathBuf>,
    map: HashMap<PathBuf, CachedRead>,
}

impl ReadCache {
    fn get(&mut self, path: &Path) -> Option<&CachedRead> {
        if self.map.contains_key(path) {
            self.touch(path);
        }
        self.map.get(path)
    }

    fn insert(&mut self, path: &Path, entry: CachedRead) {
        self.map.insert(path.to_path_buf(), entry);
        self.touch(path);
        while self.map.len() > READ_CACHE_LIMIT {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
    }

    /// Mark `path` the newest, dropping the place it had.
    fn touch(&mut self, path: &Path) {
        if let Some(at) = self.order.iter().position(|seen| seen == path) {
            self.order.remove(at);
        }
        self.order.push_back(path.to_path_buf());
    }
}

/// The process-wide read-through cache, created on first use.
fn read_cache() -> &'static Mutex<ReadCache> {
    READ_CACHE.get_or_init(|| Mutex::new(ReadCache::default()))
}

impl AuthStorageBackend for FileAuthStorageBackend {
    /// The consolidated read arm: on a cache hit, one `stat` and the
    /// cached content (no lock protocol at all — the TS session's own
    /// per-turn reads take no lock either); on a miss, the full locked
    /// protocol cycle, byte-identical to `with_lock`'s read arm, which
    /// also populates the cache. The same-process mutex still orders
    /// this against in-process writers (see [`process_lock`]), and an
    /// external write changes the stat identity, so the next read
    /// misses and re-reads fresh.
    fn read(&self) -> Result<Option<String>> {
        let lock = process_lock(&self.auth_path);
        let _process_guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now_identity = fs::metadata(&self.auth_path)
            .ok()
            .and_then(|metadata| stat_identity(&self.auth_path, &metadata));
        if let Some(identity) = now_identity {
            let mut cache = read_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = cache.get(&self.auth_path) {
                if entry.identity == identity {
                    return Ok(Some(entry.content.clone()));
                }
            }
        }
        // Miss: the full protocol read — the lock protocol is unchanged.
        self.ensure_parent_dir()?;
        self.ensure_file_exists()?;
        // A read can arrive before the document's initializer created it
        // (the up-front stat was then `None`), so the identity that pairs
        // with this read is the document as it now stands.
        let now_identity = fs::metadata(&self.auth_path)
            .ok()
            .and_then(|metadata| stat_identity(&self.auth_path, &metadata));
        let guard = self.acquire_lock()?;
        let content = fs::read_to_string(&self.auth_path).ok();
        drop(guard);
        if let (Some(identity), Some(content)) = (now_identity, content.as_deref()) {
            read_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    &self.auth_path,
                    CachedRead {
                        identity,
                        content: content.to_string(),
                    },
                );
        }
        Ok(content)
    }

    fn with_lock(
        &self,
        update: &mut dyn FnMut(Option<String>) -> Result<((), Option<String>)>,
    ) -> Result<()> {
        let lock = process_lock(&self.auth_path);
        let _process_guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.ensure_parent_dir()?;
        self.ensure_file_exists()?;
        let guard = self.acquire_lock()?;
        let current = fs::read_to_string(&self.auth_path).ok();
        let ((), next) = update(current)?;
        if let Some(next) = next {
            super::super::settings::storage::atomic_write(&self.auth_path, &next)
                .with_context(|| format!("writing {}", self.auth_path.display()))?;
            // The rename landed the temp file's permissions in place of the
            // document's; re-assert owner-only on the final path so a
            // permissive parent cannot leave the saved credentials exposed
            // on Windows (where the temp inherits ACLs at creation).
            crate::platform::perms::restrict_file(&self.auth_path)?;
        }
        drop(guard);
        Ok(())
    }

    /// An OS file lock: a holder that dies releases it with its process.
    fn hold_refresh(&self, provider: &ProviderId) -> Result<Option<fs::File>> {
        self.ensure_parent_dir()?;
        let path = refresh_lock_path(&self.auth_path, provider);
        let mut options = fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        crate::platform::perms::set_private_mode(&mut options);
        let file = options
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let deadline = std::time::Instant::now() + REFRESH_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    crate::platform::retry_sleep(std::time::Duration::from_millis(50));
                }
                Err(fs::TryLockError::WouldBlock) => {
                    anyhow::bail!("{} still held after {REFRESH_WAIT:?}", path.display())
                }
                Err(fs::TryLockError::Error(error)) => {
                    return Err(error).with_context(|| format!("locking {}", path.display()))
                }
            }
        }
    }
}

#[derive(Default)]
pub struct InMemoryAuthStorageBackend {
    value: Mutex<Option<String>>,
}

impl AuthStorageBackend for InMemoryAuthStorageBackend {
    fn with_lock(
        &self,
        update: &mut dyn FnMut(Option<String>) -> Result<((), Option<String>)>,
    ) -> Result<()> {
        let mut guard = self.value.lock().unwrap();
        let ((), next) = update(guard.clone())?;
        if let Some(next) = next {
            *guard = Some(next);
        }
        Ok(())
    }
}

/// Parse an auth document; invalid JSON or a non-object root is a load error
/// (the TS throws too).
///
/// # Errors
///
/// Returns an error when the content is not valid JSON or its root is not a
/// JSON object. Empty content parses as the default, empty document.
pub fn parse_storage_data(content: Option<&str>) -> Result<AuthStorageData> {
    let content = content.filter(|content| !content.is_empty());
    let Some(content) = content else {
        return Ok(AuthStorageData::default());
    };
    let value: serde_json::Value = serde_json::from_str(content)?;
    let serde_json::Value::Object(map) = value else {
        anyhow::bail!("Invalid auth storage: expected a JSON object");
    };
    Ok(AuthStorageData(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_backend_round_trip_and_modes() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileAuthStorageBackend::new(dir.path().join("auth.json"));
        backend
            .with_lock(&mut |current| {
                // The exclusive-create initializer writes exactly "{}".
                assert_eq!(current.as_deref(), Some("{}"));
                Ok((
                    (),
                    Some(r#"{ "openai": { "type": "api_key", "key": "sk" } }"#.to_string()),
                ))
            })
            .unwrap();
        let path = dir.path().join("auth.json");
        // Owner-only mode is a Unix guarantee; Windows inherits ACLs.
        #[cfg(unix)]
        assert_eq!(crate::platform::perms::file_mode(&path), Some(0o600));
        let data = parse_storage_data(Some(&fs::read_to_string(&path).unwrap())).unwrap();
        assert!(data.credential("openai").is_some());
    }

    /// Per-call-site served-path oracle (auth-storage.ts:206/:250 pass only
    /// `{ mode: 0o600 }`): the auth save goes through the real `with_lock`
    /// writer and takes NO fsync branch, landing the exact document bytes.
    #[test]
    fn auth_write_takes_the_ts_default_no_sync() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileAuthStorageBackend::new(dir.path().join("auth.json"));
        let document = r#"{ "openai": { "type": "api_key", "key": "sk" } }"#;
        let before = crate::settings::storage::opt_in_fsync_calls();
        backend
            .with_lock(&mut |_| Ok(((), Some(document.to_string()))))
            .unwrap();
        assert_eq!(
            crate::settings::storage::opt_in_fsync_calls(),
            before,
            "the TS-default auth write must not sync"
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("auth.json")).unwrap(),
            document
        );
    }

    #[test]
    fn parse_rejects_non_object() {
        assert!(parse_storage_data(Some("[1,2]")).is_err());
        assert_eq!(
            parse_storage_data(None).unwrap().keys(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn read_creates_the_document_like_with_lock() {
        let dir = tempfile::tempdir().unwrap();
        let backend = FileAuthStorageBackend::new(dir.path().join("auth.json"));
        // A fresh agent dir: the miss path runs the full protocol, so the
        // exclusive-create initializer writes exactly "{}" exactly as
        // `with_lock` would.
        assert_eq!(backend.read().unwrap().as_deref(), Some("{}"));
        assert!(dir.path().join("auth.json").is_file());
    }

    #[test]
    fn read_hits_do_not_run_the_lock_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let backend = FileAuthStorageBackend::new(&path);
        backend.read().unwrap();
        // A second instance on the same path: the first read populated the
        // process-wide cache, so this read is a hit and serves the cached
        // copy without touching the lock protocol.
        let backend2 = FileAuthStorageBackend::new(&path);
        assert_eq!(backend2.read().unwrap().as_deref(), Some("{}"));
        assert!(
            !crate::platform::lock_dir::LockDir::path_for(&path).exists(),
            "a read hit leaves no lock artifact"
        );
    }

    #[test]
    fn read_sees_external_atomic_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let backend = FileAuthStorageBackend::new(&path);
        backend.read().unwrap();
        // An external atomic write (the protocol every writer uses): the
        // temp file renames over the document, changing the inode, so the
        // next read must miss and return the new content.
        let temp = dir.path().join("external.tmp");
        fs::write(&temp, r#"{ "written": "externally" }"#).unwrap();
        fs::rename(&temp, &path).unwrap();
        assert_eq!(
            backend.read().unwrap().as_deref(),
            Some(r#"{ "written": "externally" }"#)
        );
    }

    #[test]
    fn read_sees_external_in_place_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let backend = FileAuthStorageBackend::new(&path);
        backend.read().unwrap();
        // An in-place external write keeps the inode but changes the
        // mtime (and here the size too): the identity must not match.
        fs::write(&path, r#"{ "rewritten": "in place" }"#).unwrap();
        assert_eq!(
            backend.read().unwrap().as_deref(),
            Some(r#"{ "rewritten": "in place" }"#)
        );
    }

    #[test]
    fn read_hits_serve_the_validated_copy_under_a_foreign_holder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let backend = FileAuthStorageBackend::new(&path);
        assert_eq!(backend.read().unwrap().as_deref(), Some("{}"));
        // A foreign lock directory (another process mid-write) would make
        // `with_lock` retry 10x and fail; a validated hit serves the
        // cached copy — the document has not changed, so locking for a
        // pure read serves nothing the TS session's in-memory read would.
        fs::create_dir(crate::platform::lock_dir::LockDir::path_for(&path)).unwrap();
        assert_eq!(backend.read().unwrap().as_deref(), Some("{}"));
        fs::remove_dir(crate::platform::lock_dir::LockDir::path_for(&path)).unwrap();
    }

    #[test]
    fn read_sees_this_process_with_lock_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let backend = FileAuthStorageBackend::new(&path);
        backend.read().unwrap();
        // A write through the unchanged `with_lock` protocol, then a read:
        // the atomic rename changes the inode, so the read misses and
        // serves what was written.
        backend
            .with_lock(&mut |current| {
                assert_eq!(current.as_deref(), Some("{}"));
                Ok(((), Some(r#"{ "written": "locally" }"#.to_string())))
            })
            .unwrap();
        assert_eq!(
            backend.read().unwrap().as_deref(),
            Some(r#"{ "written": "locally" }"#)
        );
    }
}
