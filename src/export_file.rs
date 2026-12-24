//! Publishes a finished export at a file path without touching the source database.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::lock::atomic_replace_file;
use crate::types::{Error, Result};
use crate::Database;

/// Files SquishDB may create next to a database.
const SIDECAR_SUFFIXES: &[&str] = &[
    "-wal",
    ".lock",
    ".vacuum",
    "-mvcc.log",
    "-mvcc.meta",
    "-mvcc.commit.lock",
    "-mvcc.snap.lock",
];

const MAX_SYMLINKS: usize = 40;

/// Runs `write` on a new file next to `dst`, syncs it, then renames it over `dst`. An error
/// before the rename removes the new file and leaves `dst` as it was.
///
/// A symlink keeps pointing at its target and the target is replaced. A pipe or device cannot be
/// replaced, so `write` gets it directly. Rejects the database, its sidecars and links to them.
pub(crate) fn export_to_file(
    db: &mut Database,
    dst: &Path,
    write: impl FnOnce(&mut Database, &File) -> Result<u64>,
) -> Result<u64> {
    let existing = match std::fs::metadata(dst) {
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if existing.as_ref().is_some_and(|m| !m.is_file()) {
        let out = OpenOptions::new().write(true).open(dst)?;
        return write(db, &out);
    }

    let dst = resolve(dst)?;
    reject_source_alias(&db.path, &dst)?;
    if existing.is_some() {
        // Rename ignores the mode of the file it replaces, so check write access here.
        OpenOptions::new().write(true).open(&dst)?;
    }

    let (tmp, file) = create_sibling(&dst)?;
    let result = (|| {
        #[cfg(unix)]
        if let Some(meta) = &existing {
            file.set_permissions(meta.permissions())?;
        }
        let rows = write(db, &file)?;
        file.sync_all()?;
        drop(file);
        atomic_replace_file(&tmp, &dst)?;
        Ok(rows)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Creates a file no other export uses, in the directory of `dst` so that rename stays atomic.
fn create_sibling(dst: &Path) -> io::Result<(PathBuf, File)> {
    let mut n = 0u32;
    loop {
        let tmp = dst.with_file_name(format!(".squishdb-export-{}.tmp", n));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && n < u32::MAX => n += 1,
            other => return other.map(|file| (tmp, file)),
        }
    }
}

/// Follows symlinks in the last component, including one whose target does not exist yet, and
/// canonicalizes the directory.
fn resolve(path: &Path) -> io::Result<PathBuf> {
    let mut path = path.to_path_buf();
    for _ in 0..MAX_SYMLINKS {
        match std::fs::read_link(&path) {
            Ok(target) => path = parent_dir(&path).join(target),
            Err(_) => {
                let name = path
                    .file_name()
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
                let dir = parent_dir(&path);
                // WASI cannot canonicalize. Creating the sibling reports a missing directory.
                let dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
                return Ok(dir.join(name));
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "too many levels of symbolic links",
    ))
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn reject_source_alias(db_path: &Path, dst: &Path) -> Result<()> {
    let dst_id = file_id(dst)?;
    let real_db = resolve(db_path)?;
    // Sidecar names follow the path used to open the database, which may itself be a symlink.
    for base in [db_path, &real_db] {
        for suffix in std::iter::once(&"").chain(SIDECAR_SUFFIXES) {
            let mut protected = base.as_os_str().to_os_string();
            protected.push(suffix);
            let protected = resolve(Path::new(&protected))?;
            // A sidecar may not exist yet, so its name counts too. Case is ignored because
            // Windows and macOS usually ignore it.
            let same_name = protected == dst
                || (!suffix.is_empty()
                    && protected.parent() == dst.parent()
                    && protected.as_os_str().eq_ignore_ascii_case(dst.as_os_str()));
            if same_name || (dst_id.is_some() && file_id(&protected)? == dst_id) {
                return Err(Error::InvalidData(format!(
                    "Cannot export to '{}': it is the source database or one of its files",
                    dst.display()
                )));
            }
        }
    }
    Ok(())
}

/// Volume and file number, equal for every hard link to one file. `None` if the file is missing.
#[cfg(unix)]
fn file_id(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::unix::fs::MetadataExt;
    match std::fs::metadata(path) {
        Ok(m) => Ok(Some((m.dev(), m.ino()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(windows)]
fn file_id(path: &Path) -> io::Result<Option<(u64, u64)>> {
    use std::os::windows::io::AsRawHandle;

    #[repr(C)]
    #[derive(Default)]
    struct ByHandleFileInformation {
        attributes: u32,
        times: [u32; 6],
        volume_serial: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut core::ffi::c_void,
            info: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut info = ByHandleFileInformation::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (info.index_high as u64) << 32 | info.index_low as u64;
    Ok(Some((info.volume_serial as u64, index)))
}

#[cfg(not(any(unix, windows)))]
fn file_id(_path: &Path) -> io::Result<Option<(u64, u64)>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Value;
    use crate::{export_csv, CsvOptions};
    use std::io::Write;

    /// Fails once `left` bytes are written, or on flush.
    struct FailingWriter<'a> {
        file: &'a File,
        left: usize,
        fail_flush: bool,
    }

    impl Write for FailingWriter<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::Error::other("injected write failure"));
            }
            let n = self.file.write(&buf[..buf.len().min(self.left)])?;
            self.left -= n;
            Ok(n)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                return Err(io::Error::other("injected flush failure"));
            }
            self.file.flush()
        }
    }

    type Export = fn(&mut Database, FailingWriter) -> Result<u64>;

    fn csv(db: &mut Database, out: FailingWriter) -> Result<u64> {
        export_csv(db, "t", out, &CsvOptions::default())
    }

    fn tsv(db: &mut Database, out: FailingWriter) -> Result<u64> {
        let opts = CsvOptions {
            delimiter: b'\t',
            ..CsvOptions::default()
        };
        export_csv(db, "t", out, &opts)
    }

    #[cfg(feature = "arrow")]
    fn arrow(db: &mut Database, out: FailingWriter) -> Result<u64> {
        crate::arrow_io::export_arrow(db, "t", out)
    }

    #[cfg(feature = "parquet")]
    fn parquet(db: &mut Database, out: FailingWriter) -> Result<u64> {
        crate::arrow_io::export_parquet(db, "t", out)
    }

    const EXPORTS: &[(&str, Export)] = &[
        ("csv", csv),
        ("tsv", tsv),
        #[cfg(feature = "arrow")]
        ("arrow", arrow),
        #[cfg(feature = "parquet")]
        ("parquet", parquet),
    ];

    /// 70,000 rows make two record batches, so half of the bytes is past the first output and
    /// the last byte belongs to the Arrow or Parquet footer.
    #[test]
    fn writer_failures_keep_the_previous_export() {
        let dir = std::env::temp_dir().join(format!("squishdb_export_unit_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut db = Database::open(dir.join("t.sqdb")).unwrap();
        db.execute("CREATE TABLE t (id INTEGER, s TEXT);").unwrap();
        let rows = (0..70_000i64)
            .map(|i| {
                vec![
                    Value::Integer(i),
                    Value::Text(format!("{:x}", i * 7919 * 7919)),
                ]
            })
            .collect();
        db.bulk_insert("t", rows).unwrap();

        for (name, export) in EXPORTS {
            let dst = dir.join(name);
            let mut run = |left: usize, fail_flush: bool| {
                export_to_file(&mut db, &dst, |db, file| {
                    export(
                        db,
                        FailingWriter {
                            file,
                            left,
                            fail_flush,
                        },
                    )
                })
            };
            assert_eq!(run(usize::MAX, false).unwrap(), 70_000);
            let good = std::fs::read(&dst).unwrap();
            for (left, fail_flush) in [
                (0, false),
                (good.len() / 2, false),
                (good.len() - 1, false),
                (usize::MAX, true),
            ] {
                let err = run(left, fail_flush).unwrap_err();
                assert!(err.to_string().contains("injected"), "{} {}", name, err);
                assert!(std::fs::read(&dst).unwrap() == good, "{} {}", name, left);
            }
            assert_eq!(run(usize::MAX, false).unwrap(), 70_000);
        }
        for entry in std::fs::read_dir(&dir).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(
                !name.to_string_lossy().contains("squishdb-export"),
                "{:?}",
                name
            );
        }
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn siblings_are_unique_and_never_reuse_a_file() {
        let dir = std::env::temp_dir().join(format!("squishdb_export_sib_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("out.csv");
        let (a, _fa) = create_sibling(&dst).unwrap();
        let (b, _fb) = create_sibling(&dst).unwrap();
        assert_ne!(a, b);
        assert_eq!(a.parent(), dst.parent());
        drop((_fa, _fb));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
