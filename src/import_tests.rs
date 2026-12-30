//! `import_atomically` against storage failures and a process that dies before the publish.

use std::path::{Path, PathBuf};

use crate::fault::{self, Phase, Point};
use crate::storage::StorageFile;
use crate::stream_load::{load_columns, load_rows};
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

/// Loads a new clustered table and more rows for `t`. The full pages of `t` are staged in the file.
fn compacted(db: &mut Database) -> Result<((), Option<Error>)> {
    db.import_atomically_compacted(|db| {
        create(db, "fresh")?;
        db.set_cluster_by("fresh", vec!["v".into()])?;
        load(db, "fresh", 0..500)?;
        load(db, "t", 110..900)
    })
}

#[test]
fn compacted_import_is_published_by_the_vacuum_rename() {
    let dir = TempDir::new("compacted");
    let path = dir.0.join("a.sqdb");
    let copy = dir.0.join("copy.sqdb");
    let mut db = seed(&path);
    let generation = db.storage.superblock.generation;

    // The files as a process that dies just before and just after the rename leaves them.
    for (phase, imported) in [(Phase::Before, false), (Phase::After, true)] {
        let mut victim = seed(&dir.0.join("victim.sqdb"));
        let (from, to) = (victim.path.clone(), copy.clone());
        let handler = move |p, at| {
            if (p, at) == (Point::VacuumReplace, phase) {
                std::fs::copy(&from, &to)?;
                std::fs::copy(WalFile::wal_path_for(&from), WalFile::wal_path_for(&to))?;
            }
            Ok(())
        };
        fault::with(std::rc::Rc::new(handler), || compacted(&mut victim)).unwrap();
        let mut crashed = open(&copy);
        let end = if imported { 900 } else { 110 };
        assert_eq!(ids(&mut crashed, "t"), (0..end).collect::<Vec<i64>>());
        assert_eq!(crashed.table_schema("fresh").is_some(), imported);
        let victim_path = victim.path.clone();
        drop((crashed, victim));
        for file in [&victim_path, &copy] {
            std::fs::remove_file(file).unwrap();
            let _ = std::fs::remove_file(WalFile::wal_path_for(file));
        }
    }

    assert!(compacted(&mut db).unwrap().1.is_none());
    assert_eq!(db.storage.superblock.generation, generation + 1);
    drop(db);
    let mut db = open(&path);
    assert_eq!(ids(&mut db, "t"), (0..900).collect::<Vec<i64>>());
    assert_eq!(ids(&mut db, "fresh"), (0..500).collect::<Vec<i64>>());
}

#[test]
fn compacted_import_survives_a_failed_vacuum() {
    let dir = TempDir::new("fallback");
    let path = dir.0.join("a.sqdb");
    let fail_at = |point| -> fault::Handler {
        std::rc::Rc::new(move |p, phase| {
            if (p, phase) == (point, Phase::Before) {
                return Err(std::io::Error::other("injected"));
            }
            Ok(())
        })
    };
    let mut db = seed(&path);
    // A checkpoint of an existing file does not cross these two points.
    for (i, point) in [Point::HeaderWrite, Point::VacuumReplace].into_iter().enumerate() {
        let table = format!("n{}", i);
        let res = fault::with(fail_at(point), || {
            db.import_atomically_compacted(|db| {
                create(db, &table)?;
                load(db, &table, 0..500)
            })
        });
        assert!(res.unwrap().1.is_some(), "{:?}", point);
        assert!(!dir.0.join("a.sqdb.vacuum").exists());
        // The fallback checkpoint is durable without the WAL.
        let copy = dir.0.join(format!("copy{}.sqdb", i));
        std::fs::copy(&path, &copy).unwrap();
        assert_eq!(ids(&mut open(&copy), &table), (0..500).collect::<Vec<i64>>());
        assert_eq!(ids(&mut open(&copy), "t"), (0..110).collect::<Vec<i64>>());
    }

    // A rename that may not be durable is an error, and the handle takes no more writes.
    let err = fault::with(fail_at(Point::DirSync), || compacted(&mut db)).unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{:?}", err);
    assert!(db.execute("INSERT INTO t VALUES (5000, 1);").is_err());
    drop(db);
    assert_eq!(ids(&mut open(&path), "t"), (0..900).collect::<Vec<i64>>());
}

#[test]
fn failed_load_of_a_compacted_import_restores_the_old_state() {
    let dir = TempDir::new("badload");
    let path = dir.0.join("a.sqdb");
    let mut db = seed(&path);
    let res = db.import_atomically_compacted(|db| {
        create(db, "fresh")?;
        load(db, "t", 110..900)?;
        load(db, "t", 0..1)
    });
    assert!(res.is_err());
    drop(db);
    let mut db = open(&path);
    assert!(db.table_schema("fresh").is_none());
    assert_eq!(ids(&mut db, "t"), (0..110).collect::<Vec<i64>>());
}

/// Copies the database and its WAL to a new name, as a process that dies here leaves them.
fn copy_files(from: &Path, to: &Path) {
    let (from_wal, to_wal) = (WalFile::wal_path_for(from), WalFile::wal_path_for(to));
    let _ = std::fs::remove_file(&to_wal);
    std::fs::copy(from, to).unwrap();
    if from_wal.exists() {
        std::fs::copy(from_wal, to_wal).unwrap();
    }
}

/// Whether the import of `import` is there. Fails if only a part of it is.
fn is_imported(db: &mut Database, ctx: &str) -> bool {
    let imported = db.table_schema("fresh").is_some();
    let end = if imported { 900 } else { 110 };
    assert_eq!(ids(db, "t"), (0..end).collect::<Vec<i64>>(), "{ctx}");
    if imported {
        assert_eq!(ids(db, "fresh"), (0..500).collect::<Vec<i64>>(), "{ctx}");
    }
    for v in [5, 105, 109, 110, 500, 899] {
        let found = match db.execute(&format!("SELECT id FROM t WHERE v = {v};")).unwrap().remove(0) {
            QueryResult::Rows { rows, .. } => rows.len(),
            other => panic!("{other:?}"),
        };
        assert_eq!(found, usize::from(v < end), "{ctx}: index lookup of {v}");
    }
    imported
}

fn import(db: &mut Database) -> Result<()> {
    db.import_atomically(|db| {
        create(db, "fresh")?;
        load(db, "fresh", 0..500)?;
        let rows = (110..900).map(|i| vec![Value::Integer(i), Value::Integer(i)]).collect();
        db.bulk_insert("t", rows).map(|_| ())
    })
}

#[test]
fn an_import_is_whole_or_absent_after_a_failure_at_every_boundary() {
    let dir = TempDir::new("sweep");
    std::mem::forget(seed(&dir.0.join("start.sqdb")));
    fail_at_every_boundary(&dir, import, is_imported);
}

/// A stream of rows from 110 on for a table of two columns.
fn stream(table: &str, rows: std::ops::Range<i64>) -> Vec<u8> {
    let mut stream = Vec::new();
    let name = |stream: &mut Vec<u8>, name: &str| {
        stream.extend((name.len() as u32).to_le_bytes());
        stream.extend(name.as_bytes());
    };
    name(&mut stream, table);
    stream.extend(2u32.to_le_bytes());
    for col in ["id", "v"] {
        name(&mut stream, col);
        stream.extend([ColumnType::Integer as u8, 0]);
    }
    stream.extend(((rows.end - rows.start) as u64).to_le_bytes());
    for i in rows {
        stream.push(1);
        stream.extend(i.to_le_bytes());
        stream.push(0);
    }
    stream
}

fn import_columns(db: &mut Database, table: &str) -> Result<()> {
    let rows = if table == "plain" { 110..1500 } else { 0..1390 };
    let input = std::io::Cursor::new(stream(table, rows));
    assert!(db.import_stream(input, Vec::new())?.is_none());
    Ok(())
}

/// The same for `import_stream` with a table that it loads as columns, an old one or a new one.
#[test]
fn a_stream_of_columns_is_whole_or_absent_after_a_failure_at_every_boundary() {
    for table in ["plain", "new"] {
        let dir = TempDir::new(&format!("columns_{table}"));
        let mut db = open(&dir.0.join("start.sqdb"));
        create(&mut db, "plain").unwrap();
        db.import_atomically(|db| {
            assert!(db.takes_columns("plain", 2, 1390));
            load(db, "plain", 0..110)
        })
        .unwrap();
        std::mem::forget(db);
        let is_imported = move |db: &mut Database, ctx: &str| {
            let old = ids(db, "plain");
            let imported = if table == "plain" { old.len() > 110 } else { db.table_schema("new").is_some() };
            let end = if imported && table == "plain" { 1500 } else { 110 };
            assert_eq!(old, (0..end).collect::<Vec<i64>>(), "{ctx}");
            if imported && table == "new" {
                assert_eq!(ids(db, "new"), (0..1390).collect::<Vec<i64>>(), "{ctx}");
            }
            imported
        };
        fail_at_every_boundary(&dir, |db| import_columns(db, table), is_imported);
    }
}

/// The two ways to load a stream write and sync the same things in the same order.
#[test]
fn columns_and_rows_sync_in_the_same_order() {
    let points = |columns: bool| {
        let dir = TempDir::new(&format!("order_{columns}"));
        let mut db = open(&dir.0.join("a.sqdb"));
        create(&mut db, "t").unwrap();
        let points = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = points.clone();
        let handler: fault::Handler = std::rc::Rc::new(move |point, phase| {
            seen.borrow_mut().push((point, phase));
            Ok(())
        });
        let body = stream("t", 0..790).split_off(4 + 1 + 4 + 2 * 4 + 3 + 2 * 2 + 8);
        let input = std::io::BufReader::new(std::io::Cursor::new(body));
        fault::with(handler, || {
            db.import_atomically(|db| match columns {
                true => load_columns(db, "t", input, 790),
                false => load_rows(db, "t", input, 2, 790),
            })
        })
        .unwrap();
        assert_eq!(ids(&mut db, "t").len(), 790);
        points.take()
    };
    let rows = points(false);
    assert!(rows.iter().any(|(point, _)| *point == Point::SuperblockSync), "{rows:?}");
    assert_eq!(points(true), rows);
}

/// Fails or kills an import into `start.sqdb` at every write and sync. All rows of it are there
/// afterwards, or none. `is_imported` tells which, and fails if only a part of them is.
fn fail_at_every_boundary(
    dir: &TempDir,
    import: impl Fn(&mut Database) -> Result<()>,
    is_imported: impl Fn(&mut Database, &str) -> bool + Clone + 'static,
) {
    let (start, path, copy) = (dir.0.join("start.sqdb"), dir.0.join("a.sqdb"), dir.0.join("copy.sqdb"));

    // A process that dies.
    copy_files(&start, &path);
    let points = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let handler = {
        let (points, path, copy) = (points.clone(), path.clone(), copy.clone());
        let is_imported = is_imported.clone();
        let published = std::cell::Cell::new(false);
        move |p, phase| {
            points.borrow_mut().push(p);
            copy_files(&path, &copy);
            let ctx = format!("killed at {p:?} {phase:?}");
            let imported = fault::with(std::rc::Rc::new(|_, _| Ok(())), || is_imported(&mut open(&copy), &ctx));
            assert!(imported || !published.get(), "{p:?} {phase:?} lost the import");
            published.set(imported);
            Ok(())
        }
    };
    let mut db = open(&path);
    fault::with(std::rc::Rc::new(handler), || import(&mut db)).unwrap();
    assert!(is_imported(&mut db, "no failure"));
    drop(db);
    let points = points.take();
    assert!(points.iter().filter(|p| **p == Point::PageWrite).count() > 60, "{points:?}");

    // One operation that fails, or all of them from there on.
    for (boundary, point) in points.iter().enumerate() {
        for sticky in [false, true] {
            let ctx = format!("boundary {boundary} {point:?}, sticky {sticky}");
            copy_files(&start, &path);
            let mut db = open(&path);
            let hits = std::cell::Cell::new(0);
            let handler: fault::Handler = std::rc::Rc::new(move |_, _| {
                let hit = hits.replace(hits.get() + 1);
                if hit == boundary || sticky && hit > boundary {
                    return Err(std::io::Error::other("injected"));
                }
                Ok(())
            });
            let done = fault::with(handler, || {
                let done = import(&mut db).is_ok();
                assert_eq!(is_imported(&mut db, &ctx), done, "{ctx}");
                if sticky {
                    drop(db);
                } else {
                    // Process death, so no checkpoint on close.
                    copy_files(&path, &copy);
                    let imported = is_imported(&mut open(&copy), &ctx);
                    assert!(imported == done || *point == Point::SuperblockSync, "{ctx}");
                    drop(db);
                }
                done
            });
            let mut db = open(&path);
            let imported = is_imported(&mut db, &ctx);
            let unknown = matches!(point, Point::SuperblockWrite | Point::SuperblockSync);
            assert!(imported == done || sticky && unknown, "{ctx}: returned {done}, on disk {imported}");
            if !imported {
                import(&mut db).unwrap();
            }
            drop(db);
            assert!(is_imported(&mut open(&path), &ctx), "{ctx}");
        }
    }
}

/// The number of workers changes no byte of the file.
#[test]
fn workers_do_not_change_the_file_of_a_load() {
    let dir = TempDir::new("workers");
    let row = |i: i64| {
        let n = i * 7919 % 10_007;
        let null = |v: Value| if n % 13 == 0 { Value::Null } else { v };
        let real = [f64::NAN, -0.0, 0.25 * n as f64][i as usize % 3];
        vec![
            Value::Integer(i),
            null(Value::Integer(n)),
            null(Value::Real(real)),
            null(Value::Text(format!("u{i}"))),
            Value::Text("long ".repeat(n as usize % 60)),
        ]
    };
    let mut want: Option<Vec<u8>> = None;
    for workers in [1, 2, 4, 8] {
        let path = dir.0.join(format!("{workers}.sqdb"));
        let opts = DbOptions { page_rows: 1000, parallel_workers: workers, ..DbOptions::default() };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, r REAL, u TEXT UNIQUE, s TEXT);
             CREATE INDEX ix_n ON t (n, s);",
        )
        .unwrap();
        db.import_atomically(|db| {
            db.bulk_insert("t", (0..5500).map(row).collect())?;
            db.bulk_insert("t", (5500..9100).map(row).collect())
        })
        .unwrap();
        drop(db);
        let file = std::fs::read(&path).unwrap();
        assert!(*want.get_or_insert_with(|| file.clone()) == file, "{workers} workers");
    }
}

/// `bulk_insert` converts the values in place, `insert_batch` copies them. Both store the same rows
/// or stop at the same row with the same message, and a rejected batch leaves nothing.
#[test]
fn a_bulk_load_converts_and_rejects_rows_like_an_insert() {
    let dir = TempDir::new("convert");
    let row = |i: i64| {
        let id = if i % 5 == 0 { Value::Null } else { Value::Integer(3 * i) };
        let blob = [Value::Text(format!("é{i}")), Value::Blob(vec![i as u8; 3]), Value::Null][i as usize % 3].clone();
        vec![id, Value::Integer(i), blob, Value::Text(format!("text {i}"))]
    };
    let (text, null) = (Value::Text("x".into()), Value::Null);
    // The values that are wrong, as row, column and value.
    let batches: [&[(usize, usize, &Value)]; 9] = [
        &[],
        &[(2250, 0, &text)],
        &[(2250, 1, &text), (300, 3, &null)],
        &[(300, 1, &text), (2250, 3, &null)],
        &[(1350, 3, &null), (1350, 1, &text)],
        &[(2900, 1, &text), (1500, 2, &Value::Integer(1)), (1500, 3, &null), (2100, 0, &text)],
        &[(1950, 3, &Value::Integer(7))],
        &[(2999, 2, &Value::Real(0.5))],
        &[(900, 0, &Value::Integer(3)), (2999, 3, &null)],
    ];
    // The first one copies, the others load with 1, 2, 4 and 8 workers.
    let mut dbs = [0, 1, 2, 4, 8].map(|workers| {
        let opts = DbOptions { page_rows: 64, parallel_workers: workers.max(1), ..DbOptions::default() };
        let mut db = Database::open_with_options(dir.0.join(format!("{workers}")), opts).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, r REAL, b BLOB, s TEXT NOT NULL);").unwrap();
        db
    });
    let show = |db: &mut Database| format!("{:?}", db.scan_all("t").unwrap());
    for wrong in batches {
        let mut rows: Vec<_> = (0..5000).map(row).collect();
        for &(r, c, v) in wrong {
            rows[r][c] = v.clone();
        }
        let before = show(&mut dbs[0]);
        let copied = dbs[0].insert_batch("t", rows.clone()).map_err(|e| e.to_string());
        let after = show(&mut dbs[0]);
        assert_eq!(copied.is_ok(), wrong.is_empty());
        assert_eq!(after == before, copied.is_err());
        for db in &mut dbs[1..] {
            assert_eq!(db.bulk_insert("t", rows.clone()).map_err(|e| e.to_string()), copied);
            assert!(show(db) == after);
        }
    }
}

/// Rows that reach the byte limit go to disk as short pages, also with rows of earlier batches.
#[test]
fn a_bulk_load_cuts_pages_at_the_byte_limit() {
    let dir = TempDir::new("page_bytes");
    let mut db = open(&dir.0.join("db.sqdb"));
    // A page takes an eighth of the memory limit.
    db.set_memory_limit(Some(8 * 400_000));
    db.execute("CREATE TABLE t (b BLOB);").unwrap();
    // `rows` rows that count as `bytes` bytes each.
    let batch = |rows: usize, bytes: usize| vec![vec![Value::Blob(vec![7; bytes - 96])]; rows];
    let row = crate::types::Row { rowid: 1, values: batch(1, 4096).remove(0) };
    assert_eq!(crate::memory::row_bytes(&row), 4096);
    let mut load = |rows, bytes| {
        db.bulk_insert("t", batch(rows, bytes)).unwrap();
        let pages = &db.catalog.tables[0].pages;
        pages.iter().map(|p| p.row_count).collect::<Vec<_>>()
    };
    assert_eq!(load(100, 4096), [64]);
    // 46 rows with 188,416 bytes wait.
    assert_eq!(load(10, 4096), [64]);
    assert_eq!(load(15, 16_384), [64, 59, 2]);
    assert_eq!(load(70, 16_384), [64, 59, 2, 25, 25, 14]);
}
