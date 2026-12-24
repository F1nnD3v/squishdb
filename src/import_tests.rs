//! `import_atomically` against storage failures and a process that dies before the publish.

use std::path::{Path, PathBuf};

use crate::storage::StorageFile;
use crate::types::{ColumnDef, ColumnType, Error, Result, Value};
use crate::wal::WalFile;
use crate::{Database, DbOptions, QueryResult};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("squishdb_import_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path) -> Database {
    let opts = DbOptions {
        page_rows: 64,
        parallel_workers: 2,
        ..DbOptions::default()
    };
    Database::open_with_options(path, opts).unwrap()
}

fn ids(db: &mut Database, table: &str) -> Vec<i64> {
    let sql = format!("SELECT id FROM {} ORDER BY id;", table);
    match db.execute(&sql).unwrap().remove(0) {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| match r[0] {
                Value::Integer(i) => i,
                ref other => panic!("bad id {:?}", other),
            })
            .collect(),
        other => panic!("{:?}", other),
    }
}

/// 100 rows on disk and 10 rows that are only in the WAL.
fn seed(path: &Path) -> Database {
    let mut db = open(path);
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER);").unwrap();
    db.execute("CREATE INDEX ix_v ON t (v);").unwrap();
    load(&mut db, "t", 0..100).unwrap();
    db.checkpoint().unwrap();
    for i in 100..110 {
        db.execute(&format!("INSERT INTO t VALUES ({}, {});", i, i)).unwrap();
    }
    db
}

fn load(db: &mut Database, table: &str, range: std::ops::Range<i64>) -> Result<()> {
    let rows: Vec<Vec<Value>> = range.map(|i| vec![Value::Integer(i), Value::Integer(i)]).collect();
    for chunk in rows.chunks(50) {
        db.bulk_insert(table, chunk.to_vec())?;
    }
    Ok(())
}

fn create(db: &mut Database, table: &str) -> Result<()> {
    let col = |name: &str| ColumnDef {
        name: name.into(),
        col_type: ColumnType::Integer,
        primary_key: false,
        not_null: false,
        unique: false,
        default_value: None,
    };
    db.create_table(table, vec![col("id"), col("v")])
}

#[test]
fn process_death_before_publish_recovers_the_old_state() {
    let dir = TempDir::new("death");
    let path = dir.0.join("a.sqdb");
    let copy = dir.0.join("copy.sqdb");
    let mut db = seed(&path);
    let old: Vec<i64> = (0..110).collect();

    db.import_atomically(|db| {
        create(db, "fresh")?;
        load(db, "fresh", 0..500)?;
        load(db, "t", 110..900)?;
        // The files as a process that dies here leaves them.
        std::fs::copy(&path, &copy)?;
        std::fs::copy(WalFile::wal_path_for(&path), WalFile::wal_path_for(&copy))?;
        Ok(())
    })
    .unwrap();

    let mut crashed = open(&copy);
    assert_eq!(ids(&mut crashed, "t"), old);
    assert!(crashed.table_schema("fresh").is_none());
    // The recovered database accepts the same import.
    crashed.import_atomically(|db| load(db, "t", 110..900)).unwrap();
    drop(crashed);
    assert_eq!(ids(&mut open(&copy), "t"), (0..900).collect::<Vec<i64>>());

    // The import that returned Ok is on disk without a WAL.
    drop(db);
    let _ = std::fs::remove_file(WalFile::wal_path_for(&path));
    let mut db = open(&path);
    assert_eq!(ids(&mut db, "t"), (0..900).collect::<Vec<i64>>());
    assert_eq!(ids(&mut db, "fresh").len(), 500);
}

#[test]
fn failed_publish_restores_the_old_state() {
    let dir = TempDir::new("publish");
    let path = dir.0.join("a.sqdb");
    let mut db = seed(&path);
    let old: Vec<i64> = (0..110).collect();

    let err = db
        .import_atomically(|db| {
            create(db, "fresh")?;
            load(db, "t", 110..900)?;
            // Later writes, including the catalog commit, fail on this handle.
            let sb = db.storage.superblock.clone();
            db.storage = StorageFile::open_data_handle_readonly(&path, sb)?;
            Ok(())
        })
        .unwrap_err();
    assert!(matches!(err, Error::Sql(_)), "{:?}", err);
    assert!(!db.in_transaction());
    assert!(db.table_schema("fresh").is_none());
    assert_eq!(db.table_schema("t").unwrap().next_rowid, 110);
    assert_eq!(ids(&mut db, "t"), old);
    drop(db);

    let mut db = open(&path);
    assert!(db.table_schema("fresh").is_none());
    assert_eq!(ids(&mut db, "t"), old);
}

#[test]
fn failed_wal_truncate_after_publish_keeps_the_import() {
    let dir = TempDir::new("truncate");
    let path = dir.0.join("a.sqdb");
    let mut db = seed(&path);
    let wal_path = WalFile::wal_path_for(&path);
    let wal_before = std::fs::metadata(&wal_path).unwrap().len();
    assert!(wal_before > 0);

    db.wal.make_file_unwritable_for_test().unwrap();
    db.import_atomically(|db| load(db, "t", 110..900)).unwrap();
    assert_eq!(std::fs::metadata(&wal_path).unwrap().len(), wal_before);
    db.wal = WalFile::open(&path).unwrap();
    // This frame lands behind the ten frames that the import made obsolete.
    db.execute("INSERT INTO t VALUES (900, 900);").unwrap();
    let copy = dir.0.join("copy.sqdb");
    std::fs::copy(&path, &copy).unwrap();
    std::fs::copy(&wal_path, WalFile::wal_path_for(&copy)).unwrap();

    let all: Vec<i64> = (0..901).collect();
    assert_eq!(ids(&mut db, "t"), all);
    assert_eq!(ids(&mut open(&copy), "t"), all);
}

#[test]
fn failed_import_reuses_its_space() {
    let dir = TempDir::new("space");
    let path = dir.0.join("a.sqdb");
    let mut db = seed(&path);
    let before = db.storage.superblock.data_end_offset;
    for _ in 0..3 {
        let res: Result<()> = db.import_atomically(|db| {
            load(db, "t", 110..900)?;
            assert!(db.storage.superblock.data_end_offset > before);
            load(db, "t", 0..1)
        });
        assert!(res.is_err());
        assert_eq!(db.storage.superblock.data_end_offset, before);
    }
    db.import_atomically(|db| load(db, "t", 110..900)).unwrap();
    drop(db);
    assert_eq!(ids(&mut open(&path), "t"), (0..900).collect::<Vec<i64>>());
}
