//! `Database::backup_to` and SQL `BACKUP TO` snapshot contract.
//!
//! A successful backup holds the committed state its caller sees and opens
//! without any sidecar. An unsupported state returns an error and leaves the
//! previous backup alone. Injected I/O failures are covered in `src/backup.rs`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use squishdb::types::{Error, Result, Value};
use squishdb::{Database, DbOptions, QueryResult, SharedDatabase};

const OLD_BACKUP: &[u8] = b"PREVIOUS BACKUP BYTES";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("squishdb_backup_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts() -> DbOptions {
    DbOptions { page_rows: 64, auto_checkpoint_rows: 1_000_000, ..DbOptions::default() }
}

fn rows(res: Vec<QueryResult>) -> Vec<Vec<Value>> {
    res.into_iter()
        .find_map(|r| match r {
            QueryResult::Rows { rows, .. } => Some(rows),
            _ => None,
        })
        .unwrap_or_default()
}

fn ints(res: Vec<QueryResult>) -> Vec<i64> {
    rows(res)
        .into_iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref other => panic!("expected an integer, got {:?}", other),
        })
        .collect()
}

/// Copies only the backup file to an empty directory, then opens it there.
fn open_alone<T>(backup: &Path, tag: &str, check: impl FnOnce(&mut Database) -> T) -> T {
    let dir = TempDir::new(&format!("alone_{}", tag));
    let p = dir.path("restored.sqdb");
    std::fs::copy(backup, &p).unwrap();
    let mut db = Database::open_with_options(&p, opts()).unwrap();
    check(&mut db)
}

fn ids(backup: &Path, tag: &str) -> Vec<i64> {
    open_alone(backup, tag, |db| ints(db.execute("SELECT id FROM t ORDER BY id;").unwrap()))
}

/// Runs a backup through the Rust API or through SQL.
fn backup(db: &mut Database, dst: &Path, sql: bool) -> Result<()> {
    if sql {
        db.execute(&format!("BACKUP TO '{}';", dst.display())).map(|_| ())
    } else {
        db.backup_to(dst)
    }
}

/// Row 1 is checkpointed. Row 2 is committed to the WAL only.
fn seed(db: &mut Database) {
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER);").unwrap();
    db.execute("INSERT INTO t VALUES (1, 10);").unwrap();
    db.checkpoint().unwrap();
    db.execute("INSERT INTO t VALUES (2, 20);").unwrap();
}

#[test]
fn active_transaction_backup_errors_and_keeps_old_backup() {
    for sql in [false, true] {
        let dir = TempDir::new(&format!("tx_{}", sql));
        let dst = dir.path("dst.sqdb");
        std::fs::write(&dst, OLD_BACKUP).unwrap();
        let mut db = Database::open_with_options(dir.path("src.sqdb"), opts()).unwrap();
        seed(&mut db);
        db.execute("BEGIN; INSERT INTO t VALUES (3, 30);").unwrap();

        let err = backup(&mut db, &dst, sql).expect_err("backup inside a transaction must fail");
        assert!(err.to_string().contains("transaction is active"), "{}", err);
        assert_eq!(std::fs::read(&dst).unwrap(), OLD_BACKUP);

        // The transaction survives the refusal, and the documented retry works.
        assert!(db.in_transaction());
        db.execute("ROLLBACK;").unwrap();
        backup(&mut db, &dst, sql).unwrap();
        assert_eq!(ids(&dst, &format!("tx_{}", sql)), vec![1, 2]);
    }
}

/// Not a real test: the parent runs this in a child process that exits without
/// dropping the database, so row 2 stays in the WAL.
#[test]
fn backup_child_entry() {
    let Ok(path) = std::env::var("SQUISHDB_BACKUP_CHILD") else { return };
    let mut db = Database::open_with_options(path, opts()).unwrap();
    seed(&mut db);
    std::process::exit(0);
}

#[test]
fn readonly_backup_with_wal_rows_errors_and_keeps_old_backup() {
    let dir = TempDir::new("ro_wal");
    let src = dir.path("src.sqdb");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "backup_child_entry", "--test-threads=1"])
        .env("SQUISHDB_BACKUP_CHILD", &src)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success());

    let dst = dir.path("dst.sqdb");
    std::fs::write(&dst, OLD_BACKUP).unwrap();
    for sql in [false, true] {
        let mut ro = Database::open_readonly(&src).unwrap();
        assert_eq!(ints(ro.execute("SELECT id FROM t ORDER BY id;").unwrap()), vec![1, 2]);
        let err = backup(&mut ro, &dst, sql).expect_err("the base file lacks row 2");
        assert!(err.to_string().contains("read-only"), "{}", err);
        assert_eq!(std::fs::read(&dst).unwrap(), OLD_BACKUP);
    }

    Database::open_with_options(&src, opts()).unwrap().checkpoint().unwrap();
    for sql in [false, true] {
        let mut ro = Database::open_readonly(&src).unwrap();
        backup(&mut ro, &dst, sql).unwrap();
        assert_eq!(ids(&dst, &format!("ro_wal_{}", sql)), vec![1, 2]);
    }
}

#[test]
fn readonly_backup_rejects_a_base_file_newer_than_its_view() {
    let dir = TempDir::new("ro_newer");
    let src = dir.path("src.sqdb");
    let dst = dir.path("dst.sqdb");
    std::fs::write(&dst, OLD_BACKUP).unwrap();
    let mut db = Database::open_with_options(&src, opts()).unwrap();
    seed(&mut db);
    db.checkpoint().unwrap();
    drop(db);

    let mut ro = Database::open_readonly(&src).unwrap();
    let shared = SharedDatabase::open_with_options(&src, opts()).unwrap();
    shared.connect().execute("INSERT INTO t VALUES (3, 30);").unwrap();
    // Row 3 is only in the WAL, so the base file still equals this handle's view.
    ro.backup_to(&dst).unwrap();
    assert_eq!(ids(&dst, "ro_same"), vec![1, 2]);

    std::fs::write(&dst, OLD_BACKUP).unwrap();
    shared.checkpoint().unwrap();
    let err = ro.backup_to(&dst).unwrap_err();
    assert!(matches!(err, Error::Busy(_)), "{:?}", err);
    assert_eq!(std::fs::read(&dst).unwrap(), OLD_BACKUP);
    drop(ro);

    Database::open_readonly(&src).unwrap().backup_to(&dst).unwrap();
    assert_eq!(ids(&dst, "ro_reopened"), vec![1, 2, 3]);
}

#[test]
fn writable_backup_includes_every_kind_of_wal_change() {
    for sql in [false, true] {
        let dir = TempDir::new(&format!("wal_ops_{}", sql));
        let dst = dir.path("dst.sqdb");
        let mut db = Database::open_with_options(dir.path("src.sqdb"), opts()).unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER);
             INSERT INTO t VALUES (1, 10), (2, 20), (3, 30);",
        )
        .unwrap();
        db.checkpoint().unwrap();
        db.execute(
            "INSERT INTO t VALUES (4, 40);
             UPDATE t SET v = 11 WHERE id = 1;
             DELETE FROM t WHERE id = 2;
             ALTER TABLE t ADD COLUMN note TEXT DEFAULT 'n';
             CREATE INDEX ix_v ON t (v);
             CREATE TABLE u (id INTEGER PRIMARY KEY);",
        )
        .unwrap();
        backup(&mut db, &dst, sql).unwrap();
        open_alone(&dst, &format!("wal_ops_{}", sql), |b| {
            let got = rows(b.execute("SELECT id, v, note FROM t ORDER BY id;").unwrap());
            let want: Vec<Vec<Value>> = [(1, 11), (3, 30), (4, 40)]
                .iter()
                .map(|&(id, v)| vec![Value::Integer(id), Value::Integer(v), Value::Text("n".into())])
                .collect();
            assert_eq!(format!("{:?}", got), format!("{:?}", want));
            assert_eq!(b.index_names(), vec!["ix_v".to_string()]);
            assert_eq!(ints(b.execute("SELECT id FROM t WHERE v = 11;").unwrap()), vec![1]);
            assert!(b.execute("SELECT id FROM u;").is_ok());
        });
    }
}

/// Deletes and DDL replayed from another handle's WAL leave no buffered rows,
/// so the backup must look at the WAL itself.
#[test]
fn mvcc_backup_includes_deletes_and_ddl_from_another_handle() {
    let dir = TempDir::new("mvcc_other");
    let src = dir.path("src.sqdb");
    let dst = dir.path("dst.sqdb");
    let mut db = Database::open_with_options(&src, opts()).unwrap();
    seed(&mut db);
    drop(db);

    let a = SharedDatabase::open_with_options(&src, opts()).unwrap();
    let b = SharedDatabase::open_with_options(&src, opts()).unwrap();
    let backup_sql = format!("BACKUP TO '{}';", dst.display());

    a.connect().execute("DELETE FROM t WHERE id = 1;").unwrap();
    b.connect().execute(&backup_sql).unwrap();
    assert_eq!(ids(&dst, "mvcc_delete"), vec![2]);

    b.connect().execute("CREATE TABLE u (id INTEGER PRIMARY KEY);").unwrap();
    a.connect().execute(&backup_sql).unwrap();
    open_alone(&dst, "mvcc_ddl", |d| d.execute("SELECT id FROM u;").unwrap());
}

#[test]
fn mvcc_backup_inside_a_transaction_holds_only_committed_rows() {
    let dir = TempDir::new("mvcc_tx");
    let dst = dir.path("dst.sqdb");
    let shared = SharedDatabase::open_with_options(dir.path("src.sqdb"), opts()).unwrap();
    let mut conn = shared.connect();
    conn.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER);").unwrap();
    conn.execute("INSERT INTO t VALUES (1, 10);").unwrap();
    shared.checkpoint().unwrap();
    conn.execute("INSERT INTO t VALUES (2, 20);").unwrap();
    conn.execute("BEGIN; INSERT INTO t VALUES (3, 30);").unwrap();
    conn.execute(&format!("BACKUP TO '{}';", dst.display())).unwrap();
    assert_eq!(ids(&dst, "mvcc_tx"), vec![1, 2]);
    conn.execute("COMMIT;").unwrap();
    assert_eq!(ints(conn.execute("SELECT id FROM t ORDER BY id;").unwrap()), vec![1, 2, 3]);
}

/// Each transaction writes the same number to two tables. A copy that mixed two
/// generations would hold different numbers.
#[test]
fn backups_during_concurrent_commits_never_mix_generations() {
    let dir = TempDir::new("concurrent");
    let src = dir.path("src.sqdb");
    let shared = SharedDatabase::open_with_options(&src, opts()).unwrap();
    shared
        .connect()
        .execute(
            "CREATE TABLE a (id INTEGER PRIMARY KEY, k INTEGER);
             CREATE TABLE b (id INTEGER PRIMARY KEY, k INTEGER);
             INSERT INTO a VALUES (1, 0); INSERT INTO b VALUES (1, 0);",
        )
        .unwrap();
    shared.checkpoint().unwrap();

    let pair = |p: &Path, tag: &str| {
        open_alone(p, tag, |d| {
            let a = ints(d.execute("SELECT k FROM a;").unwrap());
            let b = ints(d.execute("SELECT k FROM b;").unwrap());
            assert_eq!(a, b, "backup mixes two generations");
            a[0]
        })
    };
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut conn = shared.connect();
            let mut k = 0;
            while !done.load(Ordering::Relaxed) {
                k += 1;
                conn.execute(&format!("BEGIN; UPDATE a SET k = {k}; UPDATE b SET k = {k}; COMMIT;")).unwrap();
                if k % 3 == 0 {
                    shared.checkpoint().unwrap();
                }
            }
        });
        // Stop the writer even if an assertion below panics.
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let _stop = Stop(&done);

        let dst = dir.path("mvcc.sqdb");
        let ro_dst = dir.path("ro.sqdb");
        let mut conn = shared.connect();
        let mut last = 0;
        for _ in 0..25 {
            conn.execute(&format!("BACKUP TO '{}';", dst.display())).unwrap();
            let k = pair(&dst, "concurrent");
            assert!(k >= last, "backup went back from {} to {}", last, k);
            last = k;

            // A read-only handle either copies exactly its own view or refuses.
            let Ok(mut ro) = Database::open_readonly(&src) else { continue };
            let Ok(seen) = ro.execute("SELECT k FROM a;") else { continue };
            if ro.backup_to(&ro_dst).is_ok() {
                assert_eq!(pair(&ro_dst, "concurrent_ro"), ints(seen)[0]);
            }
        }
    });
}

#[test]
fn backup_leaves_unrelated_temp_files_alone() {
    let dir = TempDir::new("temp_name");
    let dst = dir.path("dst.sqdb");
    // The name every backup to this destination used before temp names were unique.
    let other = dir.path("dst.sqdb.backup_tmp");
    std::fs::write(&other, b"another backup in progress").unwrap();
    let mut db = Database::open_with_options(dir.path("src.sqdb"), opts()).unwrap();
    seed(&mut db);
    db.backup_to(&dst).unwrap();
    assert_eq!(std::fs::read(&other).unwrap(), b"another backup in progress");
    let temps = std::fs::read_dir(&dir.0)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with("backup_tmp"))
        .count();
    assert_eq!(temps, 1, "the backup must remove its own temp file");
}

#[test]
fn simultaneous_backups_to_one_destination_all_succeed() {
    let dir = TempDir::new("simultaneous");
    let dst = dir.path("dst.sqdb");
    std::thread::scope(|s| {
        for w in 0..4i64 {
            let (dir, dst) = (&dir, &dst);
            s.spawn(move || {
                let mut db = Database::open_with_options(dir.path(&format!("src{}.sqdb", w)), opts()).unwrap();
                db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);").unwrap();
                for i in 0..20 {
                    db.execute(&format!("INSERT INTO t VALUES ({}, 'writer {}');", w * 100 + i, w)).unwrap();
                    // Windows can refuse to replace a file that another thread is replacing.
                    match db.backup_to(dst) {
                        Err(Error::Io(e)) if cfg!(windows) && matches!(e.raw_os_error(), Some(5) | Some(32)) => {}
                        r => r.unwrap(),
                    }
                }
            });
        }
    });
    let got = ids(&dst, "simultaneous");
    let base = got[0];
    assert_eq!(got, (base..base + got.len() as i64).collect::<Vec<_>>(), "rows from two sources");
}

#[cfg(unix)]
#[test]
fn backup_keeps_source_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("mode");
    let (src, dst) = (dir.path("src.sqdb"), dir.path("dst.sqdb"));
    let mut db = Database::open_with_options(&src, opts()).unwrap();
    seed(&mut db);
    for mode in [0o600, 0o640] {
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(mode)).unwrap();
        db.backup_to(&dst).unwrap();
        assert_eq!(std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777, mode);
    }
}
