//! Copies a checkpointed database file to a backup destination.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::lock::{rename_replace, try_sync_parent_dir};
use crate::storage::StorageFile;
use crate::types::{Error, Result};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    Copy,
    Flush,
    Sync,
    Rename,
    DirSync,
}

#[cfg(test)]
thread_local! {
    static FAIL_AT: std::cell::Cell<Option<Step>> = const { std::cell::Cell::new(None) };
}

/// Lets unit tests on this thread fail one step.
fn check(_step: Step) -> std::io::Result<()> {
    #[cfg(test)]
    if FAIL_AT.with(|f| f.get()) == Some(_step) {
        return Err(std::io::Error::other(format!("injected {:?} failure", _step)));
    }
    Ok(())
}

/// Copies `src` to a synced temporary file next to `dest`, then renames it over `dest`.
///
/// `generation` is the superblock generation the caller sees. If the copy holds
/// another one, a concurrent checkpoint changed `src` and the backup fails.
/// Every error leaves `dest` as it was, except a failed directory sync after the
/// rename. That error says the new backup is already visible.
pub(crate) fn copy_and_publish(src: &Path, dest: &Path, generation: u64) -> Result<()> {
    let (tmp_path, tmp) = create_temp_sibling(dest)?;
    let published = fill(src, tmp, &tmp_path, generation).and_then(|()| {
        check(Step::Rename)?;
        Ok(rename_replace(&tmp_path, dest)?)
    });
    if let Err(e) = published {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    check(Step::DirSync).and_then(|()| try_sync_parent_dir(dest)).map_err(|e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!(
                "Backup '{}' was replaced and is visible, but its directory sync failed, so a power loss may undo the replacement: {}",
                dest.display(),
                e
            ),
        ))
    })
}

/// Creates a new file next to `dest`. `create_new` fails on an existing name,
/// so two backups never share a file, even across processes.
fn create_temp_sibling(dest: &Path) -> Result<(PathBuf, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // `fill` applies the source permissions. Keep the file private until then.
        options.mode(0o600);
    }
    loop {
        let mut os = dest.as_os_str().to_os_string();
        os.push(format!(".{}-{}.backup_tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let path = PathBuf::from(os);
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(Error::Io(e)),
        }
    }
}

/// Takes `tmp` by value so the handle is closed before the rename.
fn fill(src: &Path, mut tmp: File, tmp_path: &Path, generation: u64) -> Result<()> {
    let mut src = File::open(src)?;
    #[cfg(unix)]
    tmp.set_permissions(src.metadata()?.permissions())?;
    std::io::copy(&mut src, &mut tmp)?;
    check(Step::Copy)?;
    tmp.flush()?;
    check(Step::Flush)?;
    tmp.sync_all()?;
    check(Step::Sync)?;
    // Checkpoints append pages and the catalog, sync them, and write the superblock
    // last. The copy reads the superblocks first, so whichever generation it holds
    // is complete.
    if StorageFile::read_latest_generation(tmp_path)? != generation {
        return Err(Error::Busy(
            "Database was checkpointed after this handle read it. Reopen the handle and retry the backup".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Database;

    struct Fixture {
        dir: PathBuf,
        dest: PathBuf,
        db: Option<Database>,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("squishdb_backup_unit_{}_{}", tag, std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let mut db = Database::open(dir.join("src.sqdb")).unwrap();
            db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t VALUES (1);").unwrap();
            Fixture { dest: dir.join("dst.sqdb"), dir, db: Some(db) }
        }

        fn backup_failing_at(&mut self, step: Step) -> Result<()> {
            FAIL_AT.with(|f| f.set(Some(step)));
            let res = self.db.as_mut().unwrap().backup_to(&self.dest);
            FAIL_AT.with(|f| f.set(None));
            res
        }

        fn temp_files(&self) -> usize {
            std::fs::read_dir(&self.dir)
                .unwrap()
                .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("backup_tmp"))
                .count()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.db.take();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn failure_before_rename_returns_the_error_and_keeps_the_old_backup() {
        let mut fx = Fixture::new("pre_rename");
        for step in [Step::Copy, Step::Flush, Step::Sync, Step::Rename] {
            std::fs::write(&fx.dest, b"PREVIOUS").unwrap();
            let err = fx.backup_failing_at(step).unwrap_err();
            assert!(err.to_string().contains(&format!("injected {:?} failure", step)), "{}", err);
            assert_eq!(std::fs::read(&fx.dest).unwrap(), b"PREVIOUS", "{:?}", step);
            assert_eq!(fx.temp_files(), 0, "{:?}", step);
        }
    }

    #[test]
    fn failure_after_rename_reports_the_new_backup_as_visible() {
        let mut fx = Fixture::new("post_rename");
        std::fs::write(&fx.dest, b"PREVIOUS").unwrap();
        let err = fx.backup_failing_at(Step::DirSync).unwrap_err().to_string();
        assert!(err.contains("is visible") && err.contains("injected DirSync failure"), "{}", err);
        assert_eq!(fx.temp_files(), 0);
        let mut copy = Database::open_readonly(&fx.dest).unwrap();
        assert!(copy.execute("SELECT id FROM t;").is_ok());
    }

    #[test]
    fn real_rename_failure_removes_the_temp_file() {
        let mut fx = Fixture::new("dest_is_dir");
        std::fs::create_dir(&fx.dest).unwrap();
        let dest = fx.dest.clone();
        assert!(fx.db.as_mut().unwrap().backup_to(&dest).is_err());
        assert!(dest.is_dir());
        assert_eq!(fx.temp_files(), 0);
    }

    #[test]
    fn temp_siblings_are_distinct_and_exclusive() {
        let fx = Fixture::new("temp_names");
        let (a, _fa) = create_temp_sibling(&fx.dest).unwrap();
        let (b, _fb) = create_temp_sibling(&fx.dest).unwrap();
        assert_ne!(a, b);
        assert_eq!(fx.temp_files(), 2);
    }
}
