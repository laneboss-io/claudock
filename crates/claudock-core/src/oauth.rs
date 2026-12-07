use crate::credentials::{CredentialStore, Credentials, StoredCredentials};
use crate::profile::{Profile, hex_lower};
use crate::usage::UsageClient;
use crate::{MonitorError, VERSION};
use chrono::{DateTime, Duration, Utc};
use reqwest::blocking::Client;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::RawFd;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration as StdDuration, Instant, SystemTime, UNIX_EPOCH};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

const DEFAULT_OAUTH_CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const MAXIMUM_OAUTH_RESPONSE_BYTES: usize = 131_072;
const MAXIMUM_REFRESH_MARKER_BYTES: usize = 512;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn renameatx_np(
        fromfd: libc::c_int,
        from: *const libc::c_char,
        tofd: libc::c_int,
        to: *const libc::c_char,
        flags: libc::c_uint,
    ) -> libc::c_int;
}

// ---------------------------------------------------------------------------
// ClaudeCredentialLock (proper-lockfile-compatible directory lease)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
}

#[allow(clippy::unnecessary_cast)]
impl DirStamp {
    fn from_stat(st: &libc::stat) -> Self {
        Self {
            dev: st.st_dev as u64,
            ino: st.st_ino,
            mtime_sec: st.st_mtime,
            mtime_nsec: st.st_mtime_nsec,
        }
    }

    fn same_identity(self, other: Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }

    fn mtime_unix_secs(self) -> f64 {
        (self.mtime_sec as f64) + (self.mtime_nsec as f64) / 1_000_000_000.0
    }
}

struct HeldDirectory {
    parent_path: PathBuf,
    name: CString,
    parent_fd: RawFd,
    dir_fd: RawFd,
    parent_identity: DirStamp,
    stamp: DirStamp,
}

struct LockInner {
    stale_after: StdDuration,
    directories: Vec<HeldDirectory>,
    released: bool,
    compromised: bool,
}

/// Proper-lockfile-compatible empty directory lease with mtime heartbeat.
/// Existing locks are never stolen, even when stale.
pub struct ClaudeCredentialLock {
    inner: Arc<(Mutex<LockInner>, Condvar)>,
    heartbeat: Option<thread::JoinHandle<()>>,
}

impl ClaudeCredentialLock {
    /// Acquires directory leases using default refresh-lock timings (60s staleAfter, 4s heartbeat).
    pub fn acquire_default(paths: &[PathBuf], timeout: StdDuration) -> Result<Self, MonitorError> {
        Self::acquire(
            paths,
            timeout,
            StdDuration::from_secs(60),
            StdDuration::from_secs(4),
        )
    }

    /// Takes locks in caller's order, rolling back earlier acquisitions on timeout or error.
    /// Use `stale_after = 15s` for `.storage-write.lock` and `60s` for refresh locks.
    pub fn acquire(
        paths: &[PathBuf],
        timeout: StdDuration,
        stale_after: StdDuration,
        heartbeat_interval: StdDuration,
    ) -> Result<Self, MonitorError> {
        if paths.is_empty()
            || paths.len() > 8
            || timeout > StdDuration::from_secs(60)
            || stale_after < StdDuration::from_secs(10)
            || heartbeat_interval.is_zero()
            || heartbeat_interval > StdDuration::from_secs(5).min(stale_after / 2)
        {
            return Err(MonitorError::CredentialChanged);
        }
        let mut unique = HashSet::with_capacity(paths.len());
        for path in paths {
            if !valid_lock_path(path) || !unique.insert(path) {
                return Err(MonitorError::CredentialChanged);
            }
        }

        let inner = Arc::new((
            Mutex::new(LockInner {
                stale_after,
                directories: Vec::with_capacity(paths.len()),
                released: false,
                compromised: false,
            }),
            Condvar::new(),
        ));
        let mut lock = Self {
            inner: Arc::clone(&inner),
            heartbeat: None,
        };

        let deadline = Instant::now() + timeout;
        let acquire_result = (|| -> Result<(), MonitorError> {
            for path in paths {
                let parent_path = path
                    .parent()
                    .ok_or(MonitorError::CredentialChanged)?
                    .to_path_buf();
                let name_os = path.file_name().ok_or(MonitorError::CredentialChanged)?;
                let name_c = CString::new(name_os.as_bytes())
                    .map_err(|_| MonitorError::CredentialChanged)?;
                let parent_c = CString::new(parent_path.as_os_str().as_bytes())
                    .map_err(|_| MonitorError::CredentialChanged)?;

                // Existing config-directory symlinks are allowed, as in Claude Code.
                let parent_fd = unsafe {
                    libc::open(
                        parent_c.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    )
                };
                if parent_fd < 0 {
                    return Err(MonitorError::CredentialChanged);
                }

                struct ParentCloser {
                    fd: RawFd,
                    transferred: bool,
                }
                impl Drop for ParentCloser {
                    fn drop(&mut self) {
                        if !self.transferred {
                            unsafe {
                                libc::close(self.fd);
                            }
                        }
                    }
                }
                let mut closer = ParentCloser {
                    fd: parent_fd,
                    transferred: false,
                };

                let parent_identity = DirStamp::from_stat(&dir_fstat(parent_fd)?);

                loop {
                    lock.validate_acquired_directories()?;
                    validate_lock_parent(&parent_path, parent_fd, parent_identity)?;

                    if unsafe { libc::mkdirat(parent_fd, name_c.as_ptr(), 0o700) } == 0 {
                        let mut created_meta: libc::stat = unsafe { std::mem::zeroed() };
                        if unsafe {
                            libc::fstatat(
                                parent_fd,
                                name_c.as_ptr(),
                                &mut created_meta,
                                libc::AT_SYMLINK_NOFOLLOW,
                            )
                        } != 0
                            || (created_meta.st_mode & libc::S_IFMT) != libc::S_IFDIR
                        {
                            return Err(MonitorError::CredentialChanged);
                        }
                        let created_stamp = DirStamp::from_stat(&created_meta);
                        let dir_fd = unsafe {
                            libc::openat(
                                parent_fd,
                                name_c.as_ptr(),
                                libc::O_RDONLY
                                    | libc::O_DIRECTORY
                                    | libc::O_NOFOLLOW
                                    | libc::O_CLOEXEC,
                            )
                        };
                        if dir_fd < 0 {
                            remove_created_directory(
                                &parent_path,
                                &name_c,
                                parent_fd,
                                parent_identity,
                                created_stamp,
                                None,
                                stale_after,
                            );
                            return Err(MonitorError::CredentialChanged);
                        }
                        let held_stamp = match dir_fstat(dir_fd) {
                            Ok(st) => DirStamp::from_stat(&st),
                            Err(e) => {
                                remove_created_directory(
                                    &parent_path,
                                    &name_c,
                                    parent_fd,
                                    parent_identity,
                                    created_stamp,
                                    Some(dir_fd),
                                    stale_after,
                                );
                                unsafe {
                                    libc::close(dir_fd);
                                }
                                return Err(e);
                            }
                        };
                        if held_stamp != created_stamp {
                            remove_created_directory(
                                &parent_path,
                                &name_c,
                                parent_fd,
                                parent_identity,
                                created_stamp,
                                Some(dir_fd),
                                stale_after,
                            );
                            unsafe {
                                libc::close(dir_fd);
                            }
                            return Err(MonitorError::CredentialChanged);
                        }
                        let record = HeldDirectory {
                            parent_path: parent_path.clone(),
                            name: name_c.clone(),
                            parent_fd,
                            dir_fd,
                            parent_identity,
                            stamp: held_stamp,
                        };
                        {
                            let mut guard = inner
                                .0
                                .lock()
                                .map_err(|_| MonitorError::CredentialChanged)?;
                            if guard.released
                                || guard.compromised
                                || validate_held_directory(&record, guard.stale_after).is_err()
                            {
                                drop(guard);
                                remove_created_directory(
                                    &parent_path,
                                    &name_c,
                                    parent_fd,
                                    parent_identity,
                                    created_stamp,
                                    Some(dir_fd),
                                    stale_after,
                                );
                                unsafe {
                                    libc::close(dir_fd);
                                }
                                return Err(MonitorError::CredentialChanged);
                            }
                            guard.directories.push(record);
                        }
                        closer.transferred = true;
                        break;
                    }

                    let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                    if errno != libc::EEXIST {
                        return Err(MonitorError::CredentialChanged);
                    }
                    let mut existing: libc::stat = unsafe { std::mem::zeroed() };
                    if unsafe {
                        libc::fstatat(
                            parent_fd,
                            name_c.as_ptr(),
                            &mut existing,
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    } != 0
                    {
                        let stat_err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                        if stat_err != libc::ENOENT {
                            return Err(MonitorError::CredentialChanged);
                        }
                    } else if (existing.st_mode & libc::S_IFMT) != libc::S_IFDIR {
                        return Err(MonitorError::CredentialChanged);
                    }

                    let now = Instant::now();
                    if now >= deadline {
                        return Err(MonitorError::RefreshBusy);
                    }
                    thread::sleep(StdDuration::from_millis(50).min(deadline - now));
                }
            }
            lock.assert_owned()?;
            Ok(())
        })();

        if let Err(err) = acquire_result {
            lock.release();
            return Err(err);
        }

        let hb_inner = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("claudock-lock-heartbeat".to_owned())
            .spawn(move || {
                let (mutex, cvar) = &*hb_inner;
                let mut guard = match mutex.lock() {
                    Ok(g) => g,
                    Err(_) => return,
                };
                loop {
                    if guard.released || guard.compromised {
                        break;
                    }
                    let (next_guard, _) = match cvar.wait_timeout(guard, heartbeat_interval) {
                        Ok(res) => res,
                        Err(_) => break,
                    };
                    guard = next_guard;
                    if guard.released || guard.compromised {
                        break;
                    }
                    let stale = guard.stale_after;
                    let valid = guard
                        .directories
                        .iter()
                        .all(|d| validate_held_directory(d, stale).is_ok());
                    if !valid {
                        guard.compromised = true;
                        break;
                    }
                    let mut ok = true;
                    for dir in &mut guard.directories {
                        if touch_dir_fd(dir.dir_fd).is_err() {
                            ok = false;
                            break;
                        }
                        match dir_fstat(dir.dir_fd) {
                            Ok(st) => {
                                dir.stamp = DirStamp::from_stat(&st);
                                if validate_held_directory(dir, stale).is_err() {
                                    ok = false;
                                    break;
                                }
                            }
                            Err(_) => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        guard.compromised = true;
                        break;
                    }
                }
            })
            .ok();
        lock.heartbeat = handle;
        Ok(lock)
    }

    pub fn assert_owned(&self) -> Result<(), MonitorError> {
        let mut guard = self
            .inner
            .0
            .lock()
            .map_err(|_| MonitorError::CredentialChanged)?;
        if guard.released || guard.compromised || guard.directories.is_empty() {
            return Err(MonitorError::CredentialChanged);
        }
        let stale = guard.stale_after;
        for dir in &guard.directories {
            if validate_held_directory(dir, stale).is_err() {
                guard.compromised = true;
                self.inner.1.notify_all();
                return Err(MonitorError::CredentialChanged);
            }
        }
        Ok(())
    }

    fn validate_acquired_directories(&self) -> Result<(), MonitorError> {
        let mut guard = self
            .inner
            .0
            .lock()
            .map_err(|_| MonitorError::CredentialChanged)?;
        if guard.released || guard.compromised {
            return Err(MonitorError::CredentialChanged);
        }
        let stale = guard.stale_after;
        for dir in &guard.directories {
            if validate_held_directory(dir, stale).is_err() {
                guard.compromised = true;
                self.inner.1.notify_all();
                return Err(MonitorError::CredentialChanged);
            }
        }
        Ok(())
    }

    /// Idempotent release: stops heartbeat thread, checks ownership, removes empty lock dirs,
    /// and closes all file descriptors.
    pub fn release(&mut self) {
        {
            if let Ok(mut guard) = self.inner.0.lock() {
                if guard.released {
                    return;
                }
                guard.released = true;
                self.inner.1.notify_all();
            }
        }
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
        }
        if let Ok(mut guard) = self.inner.0.lock() {
            let stale = guard.stale_after;
            for dir in guard.directories.drain(..).rev() {
                if validate_held_directory(&dir, stale).is_ok() {
                    unsafe {
                        let _ =
                            libc::unlinkat(dir.parent_fd, dir.name.as_ptr(), libc::AT_REMOVEDIR);
                    }
                }
                unsafe {
                    libc::close(dir.dir_fd);
                    libc::close(dir.parent_fd);
                }
            }
        }
    }
}

impl Drop for ClaudeCredentialLock {
    fn drop(&mut self) {
        self.release();
    }
}

fn valid_lock_path(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    if !bytes.starts_with(b"/")
        || bytes.ends_with(b"/")
        || bytes.iter().any(|&b| b == 0 || b == b'\n' || b == b'\r')
    {
        return false;
    }
    !path
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
}

fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

fn dir_fstat(fd: RawFd) -> Result<libc::stat, MonitorError> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(MonitorError::CredentialChanged);
    }
    Ok(st)
}

fn validate_lock_parent(
    parent_path: &Path,
    parent_fd: RawFd,
    identity: DirStamp,
) -> Result<(), MonitorError> {
    let held = DirStamp::from_stat(&dir_fstat(parent_fd)?);
    let path_c = CString::new(parent_path.as_os_str().as_bytes())
        .map_err(|_| MonitorError::CredentialChanged)?;
    let mut current: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(path_c.as_ptr(), &mut current) } != 0
        || (current.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || !identity.same_identity(held)
        || !identity.same_identity(DirStamp::from_stat(&current))
    {
        return Err(MonitorError::CredentialChanged);
    }
    Ok(())
}

fn validate_held_directory(
    dir: &HeldDirectory,
    stale_after: StdDuration,
) -> Result<(), MonitorError> {
    validate_lock_parent(&dir.parent_path, dir.parent_fd, dir.parent_identity)?;
    let held = DirStamp::from_stat(&dir_fstat(dir.dir_fd)?);
    let mut entry: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe {
        libc::fstatat(
            dir.parent_fd,
            dir.name.as_ptr(),
            &mut entry,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
        || (entry.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || held != dir.stamp
        || DirStamp::from_stat(&entry) != dir.stamp
        || (now_unix_secs() - dir.stamp.mtime_unix_secs()) >= stale_after.as_secs_f64()
    {
        return Err(MonitorError::CredentialChanged);
    }
    Ok(())
}

fn remove_created_directory(
    parent_path: &Path,
    name: &CString,
    parent_fd: RawFd,
    parent_identity: DirStamp,
    stamp: DirStamp,
    opened_fd: Option<RawFd>,
    stale_after: StdDuration,
) {
    if validate_lock_parent(parent_path, parent_fd, parent_identity).is_err() {
        return;
    }
    if let Some(fd) = opened_fd {
        match dir_fstat(fd) {
            Ok(st) if DirStamp::from_stat(&st) == stamp => {}
            _ => return,
        }
    }
    let mut entry: libc::stat = unsafe { std::mem::zeroed() };
    let age = now_unix_secs() - stamp.mtime_unix_secs();
    if unsafe {
        libc::fstatat(
            parent_fd,
            name.as_ptr(),
            &mut entry,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
        && (entry.st_mode & libc::S_IFMT) == libc::S_IFDIR
        && DirStamp::from_stat(&entry) == stamp
        && (-1.0..stale_after.as_secs_f64()).contains(&age)
    {
        unsafe {
            let _ = libc::unlinkat(parent_fd, name.as_ptr(), libc::AT_REMOVEDIR);
        }
    }
}

fn touch_dir_fd(fd: RawFd) -> Result<(), MonitorError> {
    #[cfg(target_os = "macos")]
    let rc = unsafe { libc::futimes(fd, std::ptr::null()) };
    #[cfg(not(target_os = "macos"))]
    let rc = unsafe { libc::futimens(fd, std::ptr::null()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(MonitorError::CredentialChanged)
    }
}

// ---------------------------------------------------------------------------
// RefreshAttemptStore (durable secret-free refresh intent marker)
// ---------------------------------------------------------------------------

struct MarkerRecord {
    fingerprint: String,
    data: Vec<u8>,
    info: libc::stat,
}

pub struct RefreshAttemptStore;

impl RefreshAttemptStore {
    pub fn marker_name(profile: &Profile) -> String {
        let digest = Sha256::digest(CredentialStore::service_name(profile).as_bytes());
        format!(".claudock-refresh-{}.json", hex_lower(&digest[..8]))
    }

    pub fn read(profile: &Profile) -> Result<Option<String>, MonitorError> {
        with_marker_parent(profile, |parent_fd, _| {
            Ok(read_marker(parent_fd, &Self::marker_name(profile))?.map(|m| m.fingerprint))
        })
    }

    pub fn begin(profile: &Profile, fingerprint: &str) -> Result<(), MonitorError> {
        let fingerprint = normalize_fingerprint(fingerprint)?;
        let data = serde_json::to_vec(&serde_json::json!({
            "fingerprint": fingerprint,
            "version": 1
        }))
        .map_err(|_| MonitorError::RefreshUncertain)?;

        with_marker_parent(profile, |parent_fd, validate_parent| {
            let name = Self::marker_name(profile);
            let name_c = CString::new(name.as_str()).map_err(|_| MonitorError::RefreshUncertain)?;
            let mut existing: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe {
                libc::fstatat(
                    parent_fd,
                    name_c.as_ptr(),
                    &mut existing,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } == 0
            {
                return Err(MonitorError::RefreshUncertain);
            }
            if std::io::Error::last_os_error().raw_os_error() != Some(libc::ENOENT) {
                return Err(MonitorError::RefreshUncertain);
            }

            let temp_name = format!("{name}.pending-{}", Uuid::new_v4());
            let temp_c =
                CString::new(temp_name.as_str()).map_err(|_| MonitorError::RefreshUncertain)?;
            let fd = unsafe {
                libc::openat(
                    parent_fd,
                    temp_c.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            struct PendingGuard {
                fd: RawFd,
                parent_fd: RawFd,
                temp_c: CString,
                published: bool,
            }
            impl Drop for PendingGuard {
                fn drop(&mut self) {
                    unsafe {
                        libc::close(self.fd);
                        if !self.published {
                            libc::unlinkat(self.parent_fd, self.temp_c.as_ptr(), 0);
                        }
                    }
                }
            }
            let mut guard = PendingGuard {
                fd,
                parent_fd,
                temp_c: temp_c.clone(),
                published: false,
            };

            if unsafe { libc::fchmod(fd, 0o600) } != 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            write_all_fd(fd, &data).map_err(|_| MonitorError::RefreshUncertain)?;
            if unsafe { libc::fsync(fd) } != 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            validate_parent()?;
            rename_exclusive(parent_fd, &temp_c, &name_c)
                .map_err(|_| MonitorError::RefreshUncertain)?;
            guard.published = true;

            if unsafe { libc::fsync(parent_fd) } != 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            validate_parent()?;

            let mut own: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut own) } != 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            let Some(installed) = read_marker(parent_fd, &name)? else {
                return Err(MonitorError::RefreshUncertain);
            };
            if installed.data != data || !same_stat_identity(&installed.info, &own) {
                return Err(MonitorError::RefreshUncertain);
            }
            Ok(())
        })
    }

    pub fn clear(profile: &Profile, fingerprint: &str) -> Result<(), MonitorError> {
        let fingerprint = normalize_fingerprint(fingerprint)?;
        with_marker_parent(profile, |parent_fd, validate_parent| {
            let name = Self::marker_name(profile);
            let Some(marker) = read_marker(parent_fd, &name)? else {
                return Ok(());
            };
            if marker.fingerprint != fingerprint {
                return Err(MonitorError::CredentialChanged);
            }
            validate_parent()?;

            let name_c =
                CString::new(name.as_str()).map_err(|_| MonitorError::CredentialChanged)?;
            let quarantine = format!("{name}.clearing-{}", Uuid::new_v4());
            let quarantine_c =
                CString::new(quarantine.as_str()).map_err(|_| MonitorError::CredentialChanged)?;
            rename_exclusive(parent_fd, &name_c, &quarantine_c)
                .map_err(|_| MonitorError::CredentialChanged)?;

            struct RestoreGuard {
                parent_fd: RawFd,
                quarantine_c: CString,
                name_c: CString,
                verified: bool,
            }
            impl Drop for RestoreGuard {
                fn drop(&mut self) {
                    if !self.verified {
                        let _ = rename_exclusive(self.parent_fd, &self.quarantine_c, &self.name_c);
                        unsafe {
                            let _ = libc::fsync(self.parent_fd);
                        }
                    }
                }
            }
            let mut restore = RestoreGuard {
                parent_fd,
                quarantine_c: quarantine_c.clone(),
                name_c,
                verified: false,
            };

            let Some(moved) = read_marker(parent_fd, &quarantine)? else {
                return Err(MonitorError::CredentialChanged);
            };
            if !same_stat_identity(&moved.info, &marker.info) || moved.data != marker.data {
                return Err(MonitorError::CredentialChanged);
            }
            validate_parent()?;
            if unsafe { libc::unlinkat(parent_fd, quarantine_c.as_ptr(), 0) } != 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            restore.verified = true;
            if unsafe { libc::fsync(parent_fd) } != 0 {
                return Err(MonitorError::RefreshUncertain);
            }
            Ok(())
        })
    }
}

fn rename_exclusive(parent_fd: RawFd, from: &CString, to: &CString) -> Result<(), ()> {
    #[cfg(target_os = "macos")]
    {
        const RENAME_EXCL: libc::c_uint = 0x0000_0004;
        if unsafe {
            renameatx_np(
                parent_fd,
                from.as_ptr(),
                parent_fd,
                to.as_ptr(),
                RENAME_EXCL,
            )
        } == 0
        {
            Ok(())
        } else {
            Err(())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // linkat fails with EEXIST if `to` already exists, never overwriting.
        if unsafe { libc::linkat(parent_fd, from.as_ptr(), parent_fd, to.as_ptr(), 0) } != 0 {
            return Err(());
        }
        if unsafe { libc::unlinkat(parent_fd, from.as_ptr(), 0) } != 0 {
            unsafe {
                let _ = libc::unlinkat(parent_fd, to.as_ptr(), 0);
            }
            return Err(());
        }
        Ok(())
    }
}

fn normalize_fingerprint(value: &str) -> Result<String, MonitorError> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonitorError::RefreshUncertain);
    }
    Ok(value.to_ascii_lowercase())
}

fn is_private_marker(st: &libc::stat) -> bool {
    (st.st_mode & libc::S_IFMT) == libc::S_IFREG
        && (st.st_mode & 0o7777) == 0o600
        && st.st_uid == unsafe { libc::geteuid() }
        && st.st_nlink == 1
}

fn same_stat_identity(a: &libc::stat, b: &libc::stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

fn read_marker(parent_fd: RawFd, name: &str) -> Result<Option<MarkerRecord>, MonitorError> {
    let name_c = CString::new(name).map_err(|_| MonitorError::RefreshUncertain)?;
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT) {
            return Ok(None);
        }
        return Err(MonitorError::RefreshUncertain);
    }
    struct FdGuard(RawFd);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _guard = FdGuard(fd);

    let mut before: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut before) } != 0
        || !is_private_marker(&before)
        || before.st_size <= 0
        || before.st_size as usize > MAXIMUM_REFRESH_MARKER_BYTES
    {
        return Err(MonitorError::RefreshUncertain);
    }

    let mut data = Vec::with_capacity(before.st_size as usize);
    let mut buf = [0u8; MAXIMUM_REFRESH_MARKER_BYTES + 1];
    loop {
        let count = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if count < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(MonitorError::RefreshUncertain);
        }
        if count == 0 {
            break;
        }
        let n = count as usize;
        if data.len() + n > MAXIMUM_REFRESH_MARKER_BYTES {
            return Err(MonitorError::RefreshUncertain);
        }
        data.extend_from_slice(&buf[..n]);
    }

    let mut after: libc::stat = unsafe { std::mem::zeroed() };
    let mut linked: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut after) } != 0
        || unsafe {
            libc::fstatat(
                parent_fd,
                name_c.as_ptr(),
                &mut linked,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        || !is_private_marker(&after)
        || !is_private_marker(&linked)
        || !same_stat_identity(&before, &after)
        || !same_stat_identity(&before, &linked)
        || before.st_size != after.st_size
        || data.len() != after.st_size as usize
        || before.st_mtime != after.st_mtime
        || before.st_mtime_nsec != after.st_mtime_nsec
        || before.st_ctime != after.st_ctime
        || before.st_ctime_nsec != after.st_ctime_nsec
    {
        return Err(MonitorError::RefreshUncertain);
    }

    let root: Value = serde_json::from_slice(&data).map_err(|_| MonitorError::RefreshUncertain)?;
    let obj = root.as_object().ok_or(MonitorError::RefreshUncertain)?;
    if obj.len() != 2 || !obj.contains_key("version") || !obj.contains_key("fingerprint") {
        return Err(MonitorError::RefreshUncertain);
    }
    let version_ok = obj
        .get("version")
        .and_then(Value::as_f64)
        .is_some_and(|v| v == 1.0);
    let fp = obj
        .get("fingerprint")
        .and_then(Value::as_str)
        .ok_or(MonitorError::RefreshUncertain)?;
    if !version_ok {
        return Err(MonitorError::RefreshUncertain);
    }
    Ok(Some(MarkerRecord {
        fingerprint: normalize_fingerprint(fp)?,
        data,
        info: after,
    }))
}

fn with_marker_parent<T, F>(profile: &Profile, action: F) -> Result<T, MonitorError>
where
    F: FnOnce(RawFd, &dyn Fn() -> Result<(), MonitorError>) -> Result<T, MonitorError>,
{
    let path = &profile.config_directory;
    if !path.starts_with('/') || path.as_bytes().contains(&0) {
        return Err(MonitorError::RefreshUncertain);
    }
    let canonical = fs::canonicalize(path).map_err(|_| MonitorError::RefreshUncertain)?;
    let canonical_c = CString::new(canonical.as_os_str().as_bytes())
        .map_err(|_| MonitorError::RefreshUncertain)?;
    let parent_fd = unsafe {
        libc::open(
            canonical_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if parent_fd < 0 {
        return Err(MonitorError::RefreshUncertain);
    }
    struct FdGuard(RawFd);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let _guard = FdGuard(parent_fd);

    let mut original: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(parent_fd, &mut original) } != 0
        || (original.st_mode & libc::S_IFMT) != libc::S_IFDIR
        || original.st_uid != unsafe { libc::geteuid() }
        || (original.st_mode & 0o022) != 0
    {
        return Err(MonitorError::RefreshUncertain);
    }

    let path_c = CString::new(path.as_bytes()).map_err(|_| MonitorError::RefreshUncertain)?;
    let validate = || -> Result<(), MonitorError> {
        let mut current: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::stat(path_c.as_ptr(), &mut current) } != 0
            || !same_stat_identity(&current, &original)
            || (current.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || current.st_uid != unsafe { libc::geteuid() }
            || (current.st_mode & 0o022) != 0
        {
            return Err(MonitorError::RefreshUncertain);
        }
        Ok(())
    };

    validate()?;
    let res = action(parent_fd, &validate)?;
    validate()?;
    Ok(res)
}

fn write_all_fd(fd: RawFd, data: &[u8]) -> std::io::Result<()> {
    let mut offset = 0;
    while offset < data.len() {
        let count =
            unsafe { libc::write(fd, data.as_ptr().add(offset).cast(), data.len() - offset) };
        if count < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "short write",
            ));
        }
        offset += count as usize;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// OAuthRefreshResult & OAuthRefresh
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct OAuthRefreshResult {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: DateTime<Utc>,
    pub refresh_token_expires_at: Option<DateTime<Utc>>,
    pub clear_refresh_token_expires_at: bool,
    pub scopes: Vec<String>,
}

impl std::fmt::Debug for OAuthRefreshResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthRefreshResult")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .field("refresh_token_expires_at", &self.refresh_token_expires_at)
            .field(
                "clear_refresh_token_expires_at",
                &self.clear_refresh_token_expires_at,
            )
            .field("scopes", &self.scopes)
            .finish()
    }
}

impl OAuthRefreshResult {
    pub fn parse(
        data: &[u8],
        previous: &Credentials,
        now: DateTime<Utc>,
    ) -> Result<Self, MonitorError> {
        if data.len() > MAXIMUM_OAUTH_RESPONSE_BYTES {
            return Err(MonitorError::RefreshFailed);
        }
        let value: Value = serde_json::from_slice(data).map_err(|_| MonitorError::RefreshFailed)?;
        let object = value.as_object().ok_or(MonitorError::RefreshFailed)?;

        let access = object
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|s| valid_token(s))
            .ok_or(MonitorError::RefreshFailed)?
            .to_owned();

        let expires_in = object
            .get("expires_in")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0 && *v <= 315_360_000.0)
            .ok_or(MonitorError::RefreshFailed)?;

        if let Some(token_type) = object.get("token_type")
            && !token_type
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
        {
            return Err(MonitorError::RefreshFailed);
        }

        let refresh = if let Some(val) = object.get("refresh_token") {
            val.as_str()
                .filter(|s| valid_token(s))
                .ok_or(MonitorError::RefreshFailed)?
                .to_owned()
        } else {
            previous
                .refresh_token
                .as_deref()
                .filter(|s| valid_token(s))
                .ok_or(MonitorError::RefreshFailed)?
                .to_owned()
        };

        let scopes = if let Some(val) = object.get("scope") {
            let text = val.as_str().ok_or(MonitorError::RefreshFailed)?;
            text.split_whitespace().map(str::to_owned).collect()
        } else {
            previous.scopes.clone()
        };

        let rotated_refresh_token = object.contains_key("refresh_token")
            && previous.refresh_token.as_deref() != Some(refresh.as_str());

        let (refresh_expiry, clear_refresh_expiry) = match object.get("refresh_token_expires_in") {
            Some(Value::Null) | None => {
                if rotated_refresh_token
                    && previous
                        .refresh_token_expires_at
                        .is_some_and(|at| at <= now)
                {
                    (None, true)
                } else {
                    (previous.refresh_token_expires_at, false)
                }
            }
            Some(val) => {
                let secs = val
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 315_360_000.0)
                    .ok_or(MonitorError::RefreshFailed)?;
                (
                    Some(now + Duration::milliseconds((secs * 1000.0).round() as i64)),
                    false,
                )
            }
        };

        Ok(Self {
            access_token: access,
            refresh_token: refresh,
            expires_at: now + Duration::milliseconds((expires_in * 1000.0).round() as i64),
            refresh_token_expires_at: refresh_expiry,
            clear_refresh_token_expires_at: clear_refresh_expiry,
            scopes,
        })
    }

    /// Merges renewed OAuth fields into the existing credential JSON, preserving ALL unrelated
    /// root and OAuth keys (e.g. `mcpOAuth`, `keychainOverflow`) and escaping every UTF-16 code
    /// unit outside printable ASCII `0x20..=0x7E` as `\uXXXX` so `/usr/bin/security -w` always
    /// prints plain ASCII JSON for Claude Code.
    pub fn merging_into(&self, data: &[u8]) -> Result<Vec<u8>, MonitorError> {
        let mut root: Map<String, Value> =
            serde_json::from_slice(data).map_err(|_| MonitorError::CredentialChanged)?;
        let oauth = root
            .get_mut("claudeAiOauth")
            .and_then(Value::as_object_mut)
            .ok_or(MonitorError::CredentialChanged)?;
        oauth.insert(
            "accessToken".to_owned(),
            Value::String(self.access_token.clone()),
        );
        oauth.insert(
            "refreshToken".to_owned(),
            Value::String(self.refresh_token.clone()),
        );
        oauth.insert(
            "expiresAt".to_owned(),
            Value::from(self.expires_at.timestamp_millis()),
        );
        oauth.insert(
            "scopes".to_owned(),
            Value::Array(self.scopes.iter().cloned().map(Value::String).collect()),
        );
        if let Some(at) = self.refresh_token_expires_at {
            oauth.insert(
                "refreshTokenExpiresAt".to_owned(),
                Value::from(at.timestamp_millis()),
            );
        } else if self.clear_refresh_token_expires_at {
            oauth.remove("refreshTokenExpiresAt");
        }
        let serialized = serde_json::to_string(&Value::Object(root))?;
        Ok(escape_json_ascii_utf16(&serialized))
    }
}

/// Escapes every UTF-16 code unit outside printable ASCII (`0x20..=0x7E`) as lowercase `\uXXXX`,
/// matching Swift `OAuthRefresh.swift` (commit `afd9fc6`) and Claude Code byte-for-byte.
pub fn escape_json_ascii_utf16(serialized: &str) -> Vec<u8> {
    let mut escaped = Vec::with_capacity(serialized.len());
    for unit in serialized.encode_utf16() {
        if (0x20..=0x7E).contains(&unit) {
            escaped.push(unit as u8);
        } else {
            use std::fmt::Write as _;
            let mut buf = String::with_capacity(6);
            let _ = write!(&mut buf, "\\u{unit:04x}");
            escaped.extend_from_slice(buf.as_bytes());
        }
    }
    escaped
}

pub fn valid_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16_384 && value.bytes().all(|b| b > 32 && b < 127)
}

pub struct OAuthRefresh;

impl OAuthRefresh {
    pub fn endpoint() -> Result<String, MonitorError> {
        #[cfg(feature = "test-endpoints")]
        {
            let value = std::env::var("CLAUDOCK_TEST_OAUTH_ENDPOINT")
                .unwrap_or_else(|_| "http://127.0.0.1:9/oauth".to_owned());
            let url = reqwest::Url::parse(&value).map_err(|_| {
                MonitorError::Unsupported(
                    "test API base must use HTTP on literal 127.0.0.1.".to_owned(),
                )
            })?;
            if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
                return Err(MonitorError::Unsupported(
                    "test API base must use HTTP on literal 127.0.0.1.".to_owned(),
                ));
            }
            Ok(value)
        }
        #[cfg(not(feature = "test-endpoints"))]
        {
            Ok("https://platform.claude.com/v1/oauth/token".to_owned())
        }
    }

    pub fn validate_request(credentials: &Credentials) -> Result<(), MonitorError> {
        let _refresh = credentials
            .refresh_token
            .as_deref()
            .filter(|s| valid_token(s))
            .ok_or(MonitorError::LoginRequired)?;
        if !credentials.scopes.iter().any(|s| s == "user:profile") {
            return Err(MonitorError::PermissionDenied);
        }
        Ok(())
    }

    pub fn exchange(credentials: &Credentials) -> Result<OAuthRefreshResult, MonitorError> {
        Self::validate_request(credentials)?;
        let refresh = credentials.refresh_token.as_deref().unwrap();
        let body = serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": refresh,
            "client_id": credentials.client_id.as_deref().unwrap_or(DEFAULT_OAUTH_CLIENT_ID),
            "scope": credentials.scopes.join(" "),
        });

        let endpoint = Self::endpoint()?;
        let builder = Client::builder()
            .timeout(StdDuration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none());
        #[cfg(feature = "test-endpoints")]
        let builder = builder.no_proxy();
        let client = builder.build().map_err(|_| MonitorError::Network)?;

        let response = client
            .post(endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("User-Agent", format!("Claudock/{VERSION}"))
            .json(&body)
            .send()
            .map_err(|_| MonitorError::Network)?;

        let now = Utc::now();
        let status = response.status().as_u16();
        let retry = response
            .headers()
            .get("Retry-After")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| UsageClient::retry_date(Some(v), now));
        let bytes = response.bytes().map_err(|_| MonitorError::Network)?;

        Self::interpret_response(status, &bytes, retry, credentials, now)
    }

    pub fn interpret_response(
        status: u16,
        bytes: &[u8],
        retry_after: Option<DateTime<Utc>>,
        previous: &Credentials,
        now: DateTime<Utc>,
    ) -> Result<OAuthRefreshResult, MonitorError> {
        match status {
            200 => OAuthRefreshResult::parse(bytes, previous, now),
            429 => Err(MonitorError::RateLimited(retry_after)),
            403 => Err(MonitorError::PermissionDenied),
            400 | 401 => {
                if bytes.len() <= MAXIMUM_OAUTH_RESPONSE_BYTES
                    && let Ok(root) = serde_json::from_slice::<Value>(bytes)
                {
                    let code = root.get("error").and_then(Value::as_str).or_else(|| {
                        root.get("error")
                            .and_then(Value::as_object)
                            .and_then(|e| e.get("type"))
                            .and_then(Value::as_str)
                    });
                    if code == Some("invalid_grant") {
                        return Err(MonitorError::LoginRequired);
                    }
                }
                Err(MonitorError::RefreshFailed)
            }
            _ => Err(MonitorError::RefreshFailed),
        }
    }
}

// ---------------------------------------------------------------------------
// CredentialRefresher (single-flight dedup, pending-save retention, backoff)
// ---------------------------------------------------------------------------

pub type ReadCredentialsFn =
    Arc<dyn Fn(&Profile) -> Result<StoredCredentials, MonitorError> + Send + Sync>;
pub type WriteCredentialsFn =
    Arc<dyn Fn(&[u8], &StoredCredentials) -> Result<(), MonitorError> + Send + Sync>;
pub type ExchangeOAuthFn =
    Arc<dyn Fn(&Credentials) -> Result<OAuthRefreshResult, MonitorError> + Send + Sync>;
pub type ClockFn = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

pub struct RefreshDependencies {
    pub read: ReadCredentialsFn,
    pub write: WriteCredentialsFn,
    pub exchange: ExchangeOAuthFn,
    pub now: ClockFn,
}

impl RefreshDependencies {
    pub fn for_home(home: impl AsRef<Path>) -> Self {
        let home = home.as_ref().to_path_buf();
        Self {
            read: Arc::new(move |profile| CredentialStore::read_stored(profile, &home)),
            write: Arc::new(CredentialStore::write_stored),
            exchange: Arc::new(OAuthRefresh::exchange),
            now: Arc::new(Utc::now),
        }
    }
}

struct Flight {
    result: Mutex<Option<Result<Credentials, MonitorError>>>,
    cvar: Condvar,
}

impl Flight {
    fn new() -> Self {
        Self {
            result: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    fn wait(&self) -> Result<Credentials, MonitorError> {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.clone().unwrap()
    }

    fn complete(&self, outcome: Result<Credentials, MonitorError>) {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(outcome);
        self.cvar.notify_all();
    }
}

struct FailureState {
    fingerprint: String,
    until: DateTime<Utc>,
    error: MonitorError,
}

#[derive(Clone)]
struct PendingRenewal {
    posted: Credentials,
    result: OAuthRefreshResult,
}

#[derive(Default)]
struct RefresherState {
    flights: HashMap<String, Arc<Flight>>,
    failures: HashMap<String, FailureState>,
    pending: HashMap<String, PendingRenewal>,
}

pub struct CredentialRefresher {
    deps: RefreshDependencies,
    state: Mutex<RefresherState>,
}

impl CredentialRefresher {
    pub fn shared(home: impl AsRef<Path>) -> &'static Self {
        static SHARED: OnceLock<CredentialRefresher> = OnceLock::new();
        SHARED.get_or_init(|| Self::with_dependencies(RefreshDependencies::for_home(home)))
    }

    pub fn with_dependencies(deps: RefreshDependencies) -> Self {
        Self {
            deps,
            state: Mutex::new(RefresherState::default()),
        }
    }

    pub fn fingerprint(credentials: &Credentials) -> String {
        let mut hasher = Sha256::new();
        hasher.update(credentials.access_token.as_bytes());
        hasher.update([0u8]);
        hasher.update(
            credentials
                .refresh_token
                .as_deref()
                .unwrap_or_default()
                .as_bytes(),
        );
        hex_lower(&hasher.finalize())
    }

    pub fn refresh(
        &self,
        profile: &Profile,
        previous: &Credentials,
    ) -> Result<Credentials, MonitorError> {
        let key = CredentialStore::service_name(profile);
        let fingerprint = Self::fingerprint(previous);

        let flight = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = state.flights.get(&key) {
                let wait_flight = Arc::clone(existing);
                drop(state);
                return wait_flight.wait();
            }
            if let Some(failure) = state.failures.get(&key)
                && failure.fingerprint == fingerprint
                && failure.until > (self.deps.now)()
            {
                return Err(failure.error.clone());
            }
            let flight = Arc::new(Flight::new());
            state.flights.insert(key.clone(), Arc::clone(&flight));
            flight
        };

        let outcome = self.perform(profile, previous, &key);

        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.flights.remove(&key);
            match &outcome {
                Ok(_) => {
                    state.failures.remove(&key);
                }
                Err(error) => {
                    let now = (self.deps.now)();
                    let until = match error {
                        MonitorError::LoginRequired => DateTime::<Utc>::MAX_UTC,
                        MonitorError::RateLimited(Some(date)) => *date,
                        MonitorError::RateLimited(None) => now + Duration::seconds(300),
                        MonitorError::RefreshBusy
                        | MonitorError::CredentialChanged
                        | MonitorError::CredentialWriteFailed => now + Duration::seconds(60),
                        _ => now + Duration::seconds(300),
                    };
                    state.failures.insert(
                        key,
                        FailureState {
                            fingerprint,
                            until,
                            error: error.clone(),
                        },
                    );
                }
            }
        }

        flight.complete(outcome.clone());
        outcome
    }

    fn clear_attempt(
        &self,
        profile: &Profile,
        credentials: &Credentials,
    ) -> Result<(), MonitorError> {
        let fp = Self::fingerprint(credentials);
        if RefreshAttemptStore::read(profile)?.as_deref() == Some(fp.as_str()) {
            RefreshAttemptStore::clear(profile, &fp)?;
        }
        Ok(())
    }

    fn clear_pending(&self, key: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.remove(key);
        }
    }

    fn get_pending(&self, key: &str) -> Option<PendingRenewal> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.pending.get(key).cloned())
    }

    fn set_pending(&self, key: &str, pending: PendingRenewal) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.insert(key.to_owned(), pending);
        }
    }

    fn perform(
        &self,
        profile: &Profile,
        previous: &Credentials,
        key: &str,
    ) -> Result<Credentials, MonitorError> {
        if profile.discovery_note.is_some()
            || profile.is_vertex
            || !profile.config_directory.starts_with('/')
            || profile.config_directory.as_bytes().contains(&0)
        {
            return Err(MonitorError::NoCredentials);
        }

        let base_str: String = profile.config_directory.nfc().collect();
        let base = PathBuf::from(&base_str);
        let canonical = fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
        let mut canonical_lock_os = canonical.into_os_string();
        canonical_lock_os.push(".lock");
        let canonical_lock = PathBuf::from(canonical_lock_os);

        let mut refresh_lock = ClaudeCredentialLock::acquire_default(
            &[base.join(".oauth_refresh.lock"), canonical_lock],
            StdDuration::from_secs(6),
        )?;
        refresh_lock.assert_owned()?;

        let mut stored = (self.deps.read)(profile)?;
        let mut current = stored.credentials()?;
        if !current.has_same_tokens(previous) {
            self.clear_pending(key);
            self.clear_attempt(profile, previous)?;
            refresh_lock.release();
            return Ok(current);
        }

        let fingerprint = Self::fingerprint(&current);
        if let Some(recorded) = RefreshAttemptStore::read(profile)?
            && recorded != fingerprint
        {
            RefreshAttemptStore::clear(profile, &recorded)?;
        }

        let write_path = base.join(".storage-write.lock");
        if let Some(saved) = self.get_pending(key) {
            if !current.has_same_tokens(&saved.posted) {
                self.clear_pending(key);
                self.clear_attempt(profile, &saved.posted)?;
                refresh_lock.release();
                return Ok(current);
            }
        } else {
            if RefreshAttemptStore::read(profile)?.is_some() {
                return Err(MonitorError::RefreshUncertain);
            }
            if current.refresh_token.is_none() {
                return Err(MonitorError::LoginRequired);
            }
            OAuthRefresh::validate_request(&current)?;

            // Preflight write check under `.storage-write.lock` (never held across HTTP).
            {
                let mut write_lock = ClaudeCredentialLock::acquire(
                    std::slice::from_ref(&write_path),
                    StdDuration::from_secs(3),
                    StdDuration::from_secs(15),
                    StdDuration::from_secs(4),
                )?;
                write_lock.assert_owned()?;
                refresh_lock.assert_owned()?;
                stored = (self.deps.read)(profile)?;
                current = stored.credentials()?;
                if !current.has_same_tokens(previous) {
                    write_lock.release();
                    refresh_lock.release();
                    return Ok(current);
                }
                (self.deps.write)(&stored.data, &stored)?;
                stored = (self.deps.read)(profile)?;
                current = stored.credentials()?;
                if !current.has_same_tokens(previous) {
                    write_lock.release();
                    refresh_lock.release();
                    return Ok(current);
                }
                write_lock.release();
            }

            refresh_lock.assert_owned()?;
            RefreshAttemptStore::begin(profile, &Self::fingerprint(&current))?;

            let result = match (self.deps.exchange)(&current) {
                Ok(res) => res,
                Err(error) => {
                    if let Ok(replacement) = (self.deps.read)(profile)
                        && let Ok(creds) = replacement.credentials()
                        && !creds.has_same_tokens(&current)
                    {
                        self.clear_attempt(profile, &current)?;
                        refresh_lock.release();
                        return Ok(creds);
                    }
                    match error {
                        MonitorError::LoginRequired
                        | MonitorError::PermissionDenied
                        | MonitorError::RateLimited(_) => {
                            self.clear_attempt(profile, &current)?;
                            return Err(error);
                        }
                        _ => return Err(MonitorError::RefreshUncertain),
                    }
                }
            };
            self.set_pending(
                key,
                PendingRenewal {
                    posted: current.clone(),
                    result,
                },
            );
        }

        let renewal = self.get_pending(key).ok_or(MonitorError::RefreshFailed)?;
        refresh_lock.assert_owned()?;

        let mut write_lock = ClaudeCredentialLock::acquire(
            &[write_path],
            StdDuration::from_secs(3),
            StdDuration::from_secs(15),
            StdDuration::from_secs(4),
        )?;
        write_lock.assert_owned()?;
        refresh_lock.assert_owned()?;

        let latest = (self.deps.read)(profile)?;
        let latest_credentials = latest.credentials()?;
        if !latest_credentials.has_same_tokens(&renewal.posted) {
            self.clear_pending(key);
            self.clear_attempt(profile, &renewal.posted)?;
            write_lock.release();
            refresh_lock.release();
            return Ok(latest_credentials);
        }

        let merged = renewal.result.merging_into(&latest.data)?;
        (self.deps.write)(&merged, &latest)?;
        write_lock.assert_owned()?;

        let readback = (self.deps.read)(profile)?;
        let verified = readback.credentials()?;
        if verified.access_token != renewal.result.access_token
            || verified.refresh_token.as_deref() != Some(renewal.result.refresh_token.as_str())
        {
            if verified.has_same_tokens(&renewal.posted) {
                return Err(MonitorError::CredentialWriteFailed);
            }
            self.clear_pending(key);
            self.clear_attempt(profile, &renewal.posted)?;
            return Err(MonitorError::CredentialChanged);
        }

        self.clear_pending(key);
        self.clear_attempt(profile, &renewal.posted)?;
        write_lock.release();
        refresh_lock.release();
        Ok(verified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::CredentialSource;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn merging_preserves_unrelated_keys_and_escapes_utf16_ascii() {
        let seed = serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "old-tok",
                "refreshToken": "old-ref",
                "expiresAt": 1_789_000_000_000i64,
                "scopes": ["user:profile"],
                "subscriptionType": "max",
                "rateLimitTier": "default_claude_max_20x"
            },
            "mcpOAuth": {
                "fixture-server": {
                    "note": "採樣🌿",
                    "url": "https://mcp.example.com/v1"
                }
            }
        });
        let seed_bytes = serde_json::to_vec(&seed).unwrap();
        let prev = Credentials::parse(&seed_bytes).unwrap();
        let res = OAuthRefreshResult::parse(
            br#"{"access_token":"new-tok","refresh_token":"new-ref","expires_in":3600,"token_type":"Bearer","scope":"user:profile user:inference"}"#,
            &prev,
            DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        )
        .unwrap();
        let merged = res.merging_into(&seed_bytes).unwrap();
        assert!(merged.iter().all(|&b| (0x20..=0x7E).contains(&b)));
        let text = std::str::from_utf8(&merged).unwrap();
        assert!(text.contains(r"\u63a1\u6a23\ud83c\udf3f"), "got: {text}");
        let parsed: Value = serde_json::from_slice(&merged).unwrap();
        assert_eq!(parsed["claudeAiOauth"]["accessToken"], "new-tok");
        assert_eq!(parsed["claudeAiOauth"]["subscriptionType"], "max");
        assert_eq!(parsed["mcpOAuth"]["fixture-server"]["note"], "採樣🌿");
        assert_eq!(
            parsed["mcpOAuth"]["fixture-server"]["url"],
            "https://mcp.example.com/v1"
        );
    }

    #[test]
    fn directory_lock_and_attempt_marker_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let lock_path = dir.path().join(".oauth_refresh.lock");

        let mut lock = ClaudeCredentialLock::acquire(
            std::slice::from_ref(&lock_path),
            StdDuration::from_secs(1),
            StdDuration::from_secs(15),
            StdDuration::from_secs(1),
        )
        .unwrap();
        lock.assert_owned().unwrap();

        // Second acquisition times out with RefreshBusy and never steals the directory.
        let busy = ClaudeCredentialLock::acquire(
            std::slice::from_ref(&lock_path),
            StdDuration::from_millis(80),
            StdDuration::from_secs(15),
            StdDuration::from_secs(1),
        );
        assert_eq!(busy.err(), Some(MonitorError::RefreshBusy));
        lock.release();
        assert!(!lock_path.exists());

        // Attempt marker begin/read/clear lifecycle.
        let profile = Profile::new("claude-test", dir.path().to_string_lossy());
        let fp = "a".repeat(64);
        assert_eq!(RefreshAttemptStore::read(&profile).unwrap(), None);
        RefreshAttemptStore::begin(&profile, &fp).unwrap();
        assert_eq!(
            RefreshAttemptStore::read(&profile).unwrap().as_deref(),
            Some(fp.as_str())
        );
        assert_eq!(
            RefreshAttemptStore::begin(&profile, &fp),
            Err(MonitorError::RefreshUncertain)
        );
        RefreshAttemptStore::clear(&profile, &fp).unwrap();
        assert_eq!(RefreshAttemptStore::read(&profile).unwrap(), None);
    }

    #[test]
    fn refresher_retains_pending_renewal_on_save_failure_and_applies_backoff() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let cred_path = dir.path().join(".credentials.json");
        let seed = br#"{"claudeAiOauth":{"accessToken":"old-a","refreshToken":"old-r","expiresAt":1789000000000,"scopes":["user:profile"]}}"#;
        fs::write(&cred_path, seed).unwrap();
        let profile = Profile::new("claude-pending", dir.path().to_string_lossy());
        let prev = Credentials::parse(seed).unwrap();

        let exchanges = Arc::new(AtomicUsize::new(0));
        let writes = Arc::new(AtomicUsize::new(0));
        let clock = Arc::new(Mutex::new(
            DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        ));

        let stored_data = Arc::new(Mutex::new(seed.to_vec()));
        let read_data = Arc::clone(&stored_data);
        let write_data = Arc::clone(&stored_data);
        let write_count = Arc::clone(&writes);
        let exchange_count = Arc::clone(&exchanges);
        let clock_ref = Arc::clone(&clock);
        let path_clone = cred_path.clone();

        let refresher = CredentialRefresher::with_dependencies(RefreshDependencies {
            read: Arc::new(move |p| {
                let bytes = read_data.lock().unwrap().clone();
                Ok(StoredCredentials {
                    profile: p.clone(),
                    data: bytes,
                    source: CredentialSource::PlaintextFile {
                        path: path_clone.clone(),
                        device: 1,
                        inode: 1,
                    },
                })
            }),
            write: Arc::new(move |bytes, _| {
                let n = write_count.fetch_add(1, Ordering::SeqCst);
                if n == 1 {
                    // Fail the renewal save (n == 0 was preflight)!
                    return Err(MonitorError::CredentialWriteFailed);
                }
                *write_data.lock().unwrap() = bytes.to_vec();
                Ok(())
            }),
            exchange: Arc::new(move |creds| {
                exchange_count.fetch_add(1, Ordering::SeqCst);
                OAuthRefreshResult::parse(
                    br#"{"access_token":"new-a","refresh_token":"new-r","expires_in":3600,"scope":"user:profile"}"#,
                    creds,
                    DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
                )
            }),
            now: Arc::new(move || *clock_ref.lock().unwrap()),
        });

        // First attempt: preflight succeeds, exchange succeeds, save fails -> CredentialWriteFailed.
        assert_eq!(
            refresher.refresh(&profile, &prev),
            Err(MonitorError::CredentialWriteFailed)
        );
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);

        // Immediate retry within 60s backoff returns cached failure without touching storage or POSTing.
        assert_eq!(
            refresher.refresh(&profile, &prev),
            Err(MonitorError::CredentialWriteFailed)
        );
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);

        // Advance clock past 60s backoff: pending renewal is saved WITHOUT calling exchange a second time!
        *clock.lock().unwrap() = DateTime::from_timestamp(1_800_000_061, 0).unwrap();
        let renewed = refresher.refresh(&profile, &prev).unwrap();
        assert_eq!(renewed.access_token, "new-a");
        assert_eq!(renewed.refresh_token.as_deref(), Some("new-r"));
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn past_local_refresh_expiry_still_attempts_exchange_and_clears_stale_timestamp_on_rotation() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let cred_path = dir.path().join(".credentials.json");
        let now_ts = 1_800_000_000i64;
        let past_ms = (now_ts - 86_400) * 1000;
        let seed = serde_json::to_vec(&serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "old-access",
                "refreshToken": "old-refresh",
                "expiresAt": past_ms,
                "refreshTokenExpiresAt": past_ms,
                "scopes": ["user:profile"]
            }
        }))
        .unwrap();
        fs::write(&cred_path, &seed).unwrap();
        let profile = Profile::new("claude-stale-rt", dir.path().to_string_lossy());
        let prev = Credentials::parse(&seed).unwrap();

        let stored_data = Arc::new(Mutex::new(seed));
        let exchanges = Arc::new(AtomicUsize::new(0));
        let read_data = Arc::clone(&stored_data);
        let write_data = Arc::clone(&stored_data);
        let ex_count = Arc::clone(&exchanges);
        let path_clone = cred_path.clone();

        let refresher = CredentialRefresher::with_dependencies(RefreshDependencies {
            read: Arc::new(move |p| {
                let bytes = read_data.lock().unwrap().clone();
                Ok(StoredCredentials {
                    profile: p.clone(),
                    data: bytes,
                    source: CredentialSource::PlaintextFile {
                        path: path_clone.clone(),
                        device: 1,
                        inode: 1,
                    },
                })
            }),
            write: Arc::new(move |bytes, _| {
                *write_data.lock().unwrap() = bytes.to_vec();
                Ok(())
            }),
            exchange: Arc::new(move |creds| {
                ex_count.fetch_add(1, Ordering::SeqCst);
                OAuthRefreshResult::parse(
                    br#"{"access_token":"fresh-access","refresh_token":"rotated-refresh","expires_in":3600,"scope":"user:profile"}"#,
                    creds,
                    DateTime::from_timestamp(now_ts, 0).unwrap(),
                )
            }),
            now: Arc::new(move || DateTime::from_timestamp(now_ts, 0).unwrap()),
        });

        let renewed = refresher.refresh(&profile, &prev).unwrap();
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);
        assert_eq!(renewed.access_token, "fresh-access");
        assert_eq!(renewed.refresh_token.as_deref(), Some("rotated-refresh"));
        assert_eq!(renewed.refresh_token_expires_at, None);

        let saved_doc: Value = serde_json::from_slice(&stored_data.lock().unwrap()).unwrap();
        assert!(
            saved_doc["claudeAiOauth"]
                .get("refreshTokenExpiresAt")
                .is_none(),
            "stale past refreshTokenExpiresAt must be removed when server rotates refresh_token without refresh_token_expires_in"
        );

        // If previous refreshTokenExpiresAt is in the future, omitting refresh_token_expires_in preserves it.
        let future_ms = (now_ts + 86_400) * 1000;
        let future_seed = serde_json::to_vec(&serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "old-a",
                "refreshToken": "old-r",
                "expiresAt": past_ms,
                "refreshTokenExpiresAt": future_ms,
                "scopes": ["user:profile"]
            }
        }))
        .unwrap();
        let future_prev = Credentials::parse(&future_seed).unwrap();
        let res_keep = OAuthRefreshResult::parse(
            br#"{"access_token":"new-a","refresh_token":"new-r","expires_in":3600,"scope":"user:profile"}"#,
            &future_prev,
            DateTime::from_timestamp(now_ts, 0).unwrap(),
        )
        .unwrap();
        let merged_keep: Value =
            serde_json::from_slice(&res_keep.merging_into(&future_seed).unwrap()).unwrap();
        assert_eq!(
            merged_keep["claudeAiOauth"]["refreshTokenExpiresAt"],
            future_ms
        );
    }

    #[test]
    fn server_invalid_grant_returns_login_required_and_caches_per_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let cred_path = dir.path().join(".credentials.json");
        let now_ts = 1_800_000_000i64;
        let past_ms = (now_ts - 3_600) * 1000;
        let seed = serde_json::to_vec(&serde_json::json!({
            "claudeAiOauth": {
                "accessToken": "dead-access",
                "refreshToken": "dead-refresh",
                "expiresAt": past_ms,
                "refreshTokenExpiresAt": past_ms,
                "scopes": ["user:profile"]
            }
        }))
        .unwrap();
        fs::write(&cred_path, &seed).unwrap();
        let profile = Profile::new("claude-dead-rt", dir.path().to_string_lossy());
        let prev = Credentials::parse(&seed).unwrap();

        let exchanges = Arc::new(AtomicUsize::new(0));
        let ex_count = Arc::clone(&exchanges);
        let seed_c = seed.clone();
        let path_clone = cred_path.clone();

        let refresher = CredentialRefresher::with_dependencies(RefreshDependencies {
            read: Arc::new(move |p| {
                Ok(StoredCredentials {
                    profile: p.clone(),
                    data: seed_c.clone(),
                    source: CredentialSource::PlaintextFile {
                        path: path_clone.clone(),
                        device: 1,
                        inode: 1,
                    },
                })
            }),
            write: Arc::new(|_, _| Ok(())),
            exchange: Arc::new(move |creds| {
                ex_count.fetch_add(1, Ordering::SeqCst);
                OAuthRefresh::interpret_response(
                    400,
                    br#"{"error":"invalid_grant","error_description":"Refresh token revoked"}"#,
                    None,
                    creds,
                    DateTime::from_timestamp(now_ts, 0).unwrap(),
                )
            }),
            now: Arc::new(move || DateTime::from_timestamp(now_ts, 0).unwrap()),
        });

        assert_eq!(
            refresher.refresh(&profile, &prev),
            Err(MonitorError::LoginRequired)
        );
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);

        // Second attempt for the exact same token pair must return cached LoginRequired with ZERO POSTs!
        assert_eq!(
            refresher.refresh(&profile, &prev),
            Err(MonitorError::LoginRequired)
        );
        assert_eq!(exchanges.load(Ordering::SeqCst), 1);
    }
}
