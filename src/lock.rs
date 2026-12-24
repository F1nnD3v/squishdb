use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use crate::fault::{self, Point};
use crate::types::{Error, Result};

/// OS-level advisory file lock guard (`.sqdb.lock`) supporting true multi-process
/// shared (concurrent readers) and exclusive (single writer) locking via
/// Windows `LockFileEx` / Unix `flock`.
pub struct OsFileLock {
    _file: File,
    _path: PathBuf,
    exclusive: bool,
}

#[cfg(windows)]
mod sys {
    use std::fs::File;
    use std::os::windows::io::AsRawHandle;

    type Handle = *mut core::ffi::c_void;
    type Dword = u32;
    type Bool = i32;

    const LOCKFILE_FAIL_IMMEDIATELY: Dword = 0x0000_0001;
    const LOCKFILE_EXCLUSIVE_LOCK: Dword = 0x0000_0002;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: Dword,
        offset_high: Dword,
        h_event: Handle,
    }

    extern "system" {
        fn LockFileEx(
            h_file: Handle,
            dw_flags: Dword,
            dw_reserved: Dword,
            n_number_of_bytes_to_lock_low: Dword,
            n_number_of_bytes_to_lock_high: Dword,
            lp_overlapped: *mut Overlapped,
        ) -> Bool;

        fn UnlockFileEx(
            h_file: Handle,
            dw_reserved: Dword,
            n_number_of_bytes_to_unlock_low: Dword,
            n_number_of_bytes_to_unlock_high: Dword,
            lp_overlapped: *mut Overlapped,
        ) -> Bool;
    }

    pub fn try_lock(file: &File, exclusive: bool) -> std::io::Result<bool> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: core::ptr::null_mut(),
        };
        let mut flags = LOCKFILE_FAIL_IMMEDIATELY;
        if exclusive {
            flags |= LOCKFILE_EXCLUSIVE_LOCK;
        }
        let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) };
        if ok != 0 {
            Ok(true)
        } else {
            let err = std::io::Error::last_os_error();
            // ERROR_LOCK_VIOLATION (33)
            if err.raw_os_error() == Some(33) {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }

    pub fn lock_blocking(file: &File, exclusive: bool) -> std::io::Result<()> {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: core::ptr::null_mut(),
        };
        let flags = if exclusive {
            LOCKFILE_EXCLUSIVE_LOCK
        } else {
            0
        };
        let ok = unsafe { LockFileEx(file.as_raw_handle(), flags, 0, 1, 0, &mut ov) };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    pub fn unlock(file: &File) {
        let mut ov = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: core::ptr::null_mut(),
        };
        unsafe {
            let _ = UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut ov);
        }
    }
}

#[cfg(unix)]
mod sys {
    use std::fs::File;
    use std::os::unix::io::AsRawFd;

    const LOCK_SH: i32 = 1;
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const LOCK_UN: i32 = 8;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub fn try_lock(file: &File, exclusive: bool) -> std::io::Result<bool> {
        let op = if exclusive {
            LOCK_EX | LOCK_NB
        } else {
            LOCK_SH | LOCK_NB
        };
        loop {
            let rc = unsafe { flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Ok(true);
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == std::io::ErrorKind::WouldBlock {
                return Ok(false);
            }
            return Err(err);
        }
    }

    pub fn lock_blocking(file: &File, exclusive: bool) -> std::io::Result<()> {
        let op = if exclusive { LOCK_EX } else { LOCK_SH };
        loop {
            let rc = unsafe { flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    pub fn unlock(file: &File) {
        unsafe {
            let _ = flock(file.as_raw_fd(), LOCK_UN);
        }
    }
}

/// In-process lock table for targets without OS file locks (WASI, `wasm32-unknown-unknown`).
/// A WebAssembly instance is one process, so a path-keyed table keeps the same
/// shared/exclusive rules between connections inside that instance.
/// shortcut: does not coordinate separate wasm instances or tabs on the same file, add a host lock if that becomes possible.
#[cfg_attr(any(unix, windows), allow(dead_code))]
mod inproc {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::path::{Component, Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    /// Positive count = shared holders, -1 = one exclusive holder.
    fn table() -> &'static Mutex<HashMap<PathBuf, i64>> {
        static TABLE: OnceLock<Mutex<HashMap<PathBuf, i64>>> = OnceLock::new();
        TABLE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Normalizes a lock path lexically so aliases like `demo.sqdb.lock`,
    /// `./demo.sqdb.lock`, `a/../demo.sqdb.lock`, and `/demo.sqdb.lock` map
    /// to the same table key.
    fn normalize_path(path: &Path) -> PathBuf {
        let mut parts: Vec<OsString> = Vec::new();
        for comp in path.components() {
            match comp {
                Component::Prefix(p) => {
                    parts.clear();
                    parts.push(p.as_os_str().to_os_string());
                }
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir => {
                    parts.pop();
                }
                Component::Normal(s) => parts.push(s.to_os_string()),
            }
        }
        let mut out = PathBuf::new();
        for part in parts {
            out.push(part);
        }
        out
    }

    pub fn try_lock(path: &Path, exclusive: bool) -> std::io::Result<bool> {
        let key = normalize_path(path);
        let mut t = table().lock().unwrap_or_else(|e| e.into_inner());
        let held = t.get(&key).copied().unwrap_or(0);
        if exclusive {
            if held != 0 {
                return Ok(false);
            }
            t.insert(key, -1);
        } else {
            if held < 0 {
                return Ok(false);
            }
            t.insert(key, held + 1);
        }
        Ok(true)
    }

    /// Wasm runs these callers on one thread, so waiting would never end.
    /// A conflict returns `WouldBlock` instead of hanging the instance.
    pub fn lock_blocking(path: &Path, exclusive: bool) -> std::io::Result<()> {
        if try_lock(path, exclusive)? {
            Ok(())
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!("lock '{}' is held by another connection", path.display()),
            ))
        }
    }

    pub fn unlock(path: &Path) {
        let key = normalize_path(path);
        let mut t = table().lock().unwrap_or_else(|e| e.into_inner());
        match t.get(&key).copied() {
            Some(n) if n > 1 => {
                t.insert(key, n - 1);
            }
            Some(_) => {
                t.remove(&key);
            }
            None => {}
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod sys {
    pub use super::inproc::{lock_blocking, try_lock, unlock};
}

impl OsFileLock {
    pub fn lock_path_for(db_path: &Path) -> PathBuf {
        let mut os = db_path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    /// Acquires a non-blocking OS-level lock (exclusive for read-write, shared for read-only).
    /// Returns `Error::Busy` immediately if another handle/process holds a conflicting lock.
    pub fn try_acquire(db_path: &Path, exclusive: bool) -> Result<Self> {
        Self::try_acquire_path(Self::lock_path_for(db_path), db_path, exclusive)
    }

    fn open_lock_file(lock_path: &Path, exclusive: bool) -> std::io::Result<File> {
        let rw = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path);
        match rw {
            Ok(f) => Ok(f),
            Err(e) if !exclusive => {
                // Allow shared read-only locks when the directory or lock file is read-only.
                if let Ok(ro) = OpenOptions::new().read(true).open(lock_path) {
                    Ok(ro)
                } else {
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Acquires a non-blocking OS-level lock on an explicit lock file path.
    pub fn try_acquire_path(
        lock_path: PathBuf,
        display_path: &Path,
        exclusive: bool,
    ) -> Result<Self> {
        let file = Self::open_lock_file(&lock_path, exclusive)?;

        #[cfg(any(unix, windows))]
        let acquired = sys::try_lock(&file, exclusive)?;
        #[cfg(not(any(unix, windows)))]
        let acquired = sys::try_lock(&lock_path, exclusive)?;
        if !acquired {
            return Err(Error::Busy(format!(
                "Database '{}' is locked by another {} connection",
                display_path.display(),
                if exclusive { "reader/writer" } else { "writer" }
            )));
        }
        Ok(OsFileLock {
            _file: file,
            _path: lock_path,
            exclusive,
        })
    }

    /// Acquires a blocking OS-level lock on an explicit lock file path (waits until available).
    pub fn acquire_blocking_path(lock_path: PathBuf, exclusive: bool) -> Result<Self> {
        let file = Self::open_lock_file(&lock_path, exclusive)?;
        #[cfg(any(unix, windows))]
        sys::lock_blocking(&file, exclusive)?;
        #[cfg(not(any(unix, windows)))]
        sys::lock_blocking(&lock_path, exclusive)?;
        Ok(OsFileLock {
            _file: file,
            _path: lock_path,
            exclusive,
        })
    }

    pub fn is_exclusive(&self) -> bool {
        self.exclusive
    }
}

impl Drop for OsFileLock {
    fn drop(&mut self) {
        #[cfg(any(unix, windows))]
        sys::unlock(&self._file);
        #[cfg(not(any(unix, windows)))]
        sys::unlock(&self._path);
    }
}

/// Syncs the parent directory of `path` on Unix so newly created or renamed file entries are durable.
/// Ignores errors. Use `try_sync_parent_dir` to report them.
pub fn sync_parent_dir(path: &Path) {
    let _ = try_sync_parent_dir(path);
}

/// Like `sync_parent_dir`, but reports a failed fsync. Returns `Ok` where the
/// platform or filesystem has no directory fsync, or the directory is unreadable.
pub(crate) fn try_sync_parent_dir(path: &Path) -> std::io::Result<()> {
    fault::step(Point::DirSync, || {
        #[cfg(unix)]
        {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
            let dir_path = parent.unwrap_or_else(|| Path::new("."));
            if let Ok(dir) = File::open(dir_path) {
                use std::io::ErrorKind::{InvalidInput, Unsupported};
                return match dir.sync_all() {
                    Err(e) if matches!(e.kind(), InvalidInput | Unsupported) => Ok(()),
                    res => res,
                };
            }
        }
        #[cfg(not(unix))]
        let _ = path;
        Ok(())
    })
}

/// Atomically replaces `dst` with `src` without ever deleting `dst` first!
/// Uses `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` on Windows
/// and POSIX `std::fs::rename` on Unix. An error means `dst` was not replaced. A failed directory
/// sync after the rename is ignored, because `VACUUM` must reopen the new file either way.
pub fn atomic_replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    rename_replace(src, dst)?;
    sync_parent_dir(dst);
    Ok(())
}

/// The rename step of `atomic_replace_file`, without the directory sync.
pub(crate) fn rename_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }
        let src_w: Vec<u16> = src
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_w: Vec<u16> = dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
}

#[cfg(test)]
mod tests {
    use super::inproc;
    use std::path::Path;

    #[test]
    fn inproc_lock_follows_shared_and_exclusive_rules() {
        let p = Path::new("/inproc-test/a.sqdb.lock");
        assert!(inproc::try_lock(p, false).unwrap());
        assert!(inproc::try_lock(p, false).unwrap());
        assert!(
            !inproc::try_lock(p, true).unwrap(),
            "writer must wait for readers"
        );
        inproc::unlock(p);
        assert!(
            !inproc::try_lock(p, true).unwrap(),
            "one reader still holds it"
        );
        inproc::unlock(p);
        assert!(inproc::try_lock(p, true).unwrap());
        assert!(
            !inproc::try_lock(p, false).unwrap(),
            "reader must wait for writer"
        );
        assert!(!inproc::try_lock(p, true).unwrap());
        let err = inproc::lock_blocking(p, false).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        inproc::unlock(p);
        assert!(inproc::try_lock(p, false).unwrap());
        inproc::unlock(p);
        inproc::unlock(p); // extra unlock is a no-op
        assert!(inproc::try_lock(p, true).unwrap());
        inproc::unlock(p);
    }

    #[test]
    fn inproc_lock_keys_by_path() {
        let a = Path::new("/inproc-test/b1.lock");
        let b = Path::new("/inproc-test/b2.lock");
        assert!(inproc::try_lock(a, true).unwrap());
        assert!(inproc::try_lock(b, true).unwrap());
        inproc::unlock(a);
        inproc::unlock(b);
    }

    #[test]
    fn inproc_lock_normalizes_aliased_paths() {
        let aliases = [
            Path::new("demo.sqdb.lock"),
            Path::new("./demo.sqdb.lock"),
            Path::new("a/../demo.sqdb.lock"),
            Path::new("/demo.sqdb.lock"),
            Path::new("/./demo.sqdb.lock"),
        ];
        assert!(inproc::try_lock(aliases[0], true).unwrap());
        for alias in &aliases[1..] {
            assert!(
                !inproc::try_lock(alias, true).unwrap(),
                "alias '{}' must collide with exclusive lock",
                alias.display()
            );
            assert!(
                !inproc::try_lock(alias, false).unwrap(),
                "alias '{}' must block shared lock while exclusive is held",
                alias.display()
            );
            let err = inproc::lock_blocking(alias, true).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        }
        inproc::unlock(aliases[3]);
        assert!(inproc::try_lock(aliases[4], true).unwrap());
        inproc::unlock(aliases[0]);
        assert!(inproc::try_lock(aliases[2], false).unwrap());
        inproc::unlock(aliases[1]);
    }
}
