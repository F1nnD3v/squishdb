//! `DbOptions.memory_limit`: a statement returns the same result as without a limit, or it returns
//! `Error::MemoryLimit` and changes nothing.

use std::path::PathBuf;

use squishdb::types::{Error, Value};
use squishdb::{export_csv, import_csv, CsvOptions, Database, DbOptions, QueryResult, SharedDatabase};

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("squishdb_memory_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TempDir(dir)
    }

    fn open(&self, workers: usize) -> Database {
        let opts = DbOptions {
            page_rows: 256,
            parallel_workers: workers,
            ..DbOptions::default()
        };
        Database::open_with_options(self.0.join("t.sqdb"), opts).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ROWS: i64 = 6000;

/// `t` has 6,000 rows of about 200 bytes, `d` has one row per value of `t.k`.
fn fill(db: &mut Database) {
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, name TEXT, pad TEXT);
         CREATE TABLE d (k INTEGER, label TEXT);",
    )
    .unwrap();
    let row = |i: i64| {
        vec![
            Value::Integer(i),
            Value::Integer(i % 10),
            Value::Text(format!("name{}", i * 7919 % ROWS)),
            Value::Text(format!("{:0100}", i)),
        ]
    };
    db.bulk_insert("t", (0..ROWS).map(row).collect()).unwrap();
    let label = |k: i64| vec![Value::Integer(k), Value::Text(format!("label{}", k))];
    db.bulk_insert("d", (0..10).map(label).collect()).unwrap();
    db.execute("CREATE INDEX t_name ON t (name); CHECKPOINT;").unwrap();
}

fn rows(db: &mut Database, sql: &str) -> Result<Vec<Vec<Value>>, Error> {
    match db.execute(sql)?.pop() {
        Some(QueryResult::Rows { rows, .. }) => Ok(rows),
        other => panic!("{sql}: {other:?}"),
    }
}

fn assert_limited<T: std::fmt::Debug>(res: Result<T, Error>, what: &str) {
    match res {
        Err(Error::MemoryLimit(m)) => assert!(m.contains("Raise memory_limit"), "{what}: {m}"),
        other => panic!("{what}: expected Error::MemoryLimit, got {other:?}"),
    }
}

/// Every operator that keeps rows, keys or groups.
const HUNGRY: &[&str] = &[
    "SELECT * FROM t",
    "SELECT * FROM t ORDER BY pad DESC LIMIT 3000",
    "SELECT DISTINCT name FROM t ORDER BY name",
    "SELECT name, COUNT(*) AS n FROM t GROUP BY name ORDER BY name",
    "SELECT name, k, MAX(pad) FROM t GROUP BY name, k ORDER BY name",
    "SELECT k, COUNT(DISTINCT name) FROM t GROUP BY k ORDER BY k",
    "SELECT t.id, d.label FROM t JOIN d ON t.k = d.k ORDER BY t.id",
    "SELECT d.label, t.id FROM d LEFT JOIN t ON t.k = d.k ORDER BY t.id",
    "SELECT a.id, b.id FROM t AS a JOIN t AS b ON a.name = b.name ORDER BY a.id",
    "SELECT COUNT(*) AS n FROM d AS a JOIN t AS b ON a.k < b.k",
    "SELECT id, ROW_NUMBER() OVER (PARTITION BY k ORDER BY name) FROM t ORDER BY id",
    "WITH c AS (SELECT id, name FROM t) SELECT COUNT(*) AS n FROM c WHERE id > 5",
    "SELECT COUNT(*) AS n FROM d WHERE k IN (SELECT id FROM t)",
    "SELECT s.id FROM (SELECT id, pad FROM t) AS s ORDER BY s.id",
    "SELECT id, pad FROM t WHERE name >= 'name' ORDER BY id",
];

#[test]
fn a_query_is_complete_or_an_error() {
    for workers in [1, 4] {
        let dir = TempDir::new(&format!("query{workers}"));
        let mut db = dir.open(workers);
        fill(&mut db);
        for sql in HUNGRY {
            db.set_memory_limit(None);
            let expected = rows(&mut db, sql).unwrap();
            assert!(!expected.is_empty());
            // Whatever the limit is, a result that comes back is the whole result.
            let mut passed = 0;
            for shift in 12..28 {
                db.set_memory_limit(Some(1 << shift));
                match rows(&mut db, sql) {
                    Ok(got) => {
                        assert_eq!(format!("{got:?}"), format!("{expected:?}"), "{sql} at 2^{shift}");
                        passed += 1;
                    }
                    Err(Error::MemoryLimit(_)) => assert_eq!(passed, 0, "{sql} fails again at 2^{shift}"),
                    Err(e) => panic!("{sql}: {e}"),
                }
            }
            assert!(passed > 0, "{sql} never fits");
            db.set_memory_limit(Some(100_000));
            assert_limited(rows(&mut db, sql), sql);
        }
        // Few groups, the first rows of an order and pruned scans need one page at a time, whatever the table size.
        db.set_memory_limit(Some(400_000));
        assert_eq!(rows(&mut db, "SELECT k, COUNT(*), MAX(id) FROM t GROUP BY k").unwrap().len(), 10);
        assert_eq!(rows(&mut db, "SELECT * FROM t ORDER BY pad DESC LIMIT 3").unwrap().len(), 3);
        assert_eq!(rows(&mut db, "SELECT * FROM t WHERE id >= 100 AND id < 200").unwrap().len(), 100);
        assert_eq!(rows(&mut db, "SELECT id FROM t WHERE name = 'name17'").unwrap().len(), 1);
    }
}

#[test]
fn a_write_over_the_limit_changes_nothing() {
    let dir = TempDir::new("write");
    let mut db = dir.open(2);
    fill(&mut db);
    let all = "SELECT * FROM t ORDER BY id";
    let before = format!("{:?}", rows(&mut db, all).unwrap());
    let same = |db: &mut Database, what: &str| {
        db.set_memory_limit(None);
        assert_eq!(format!("{:?}", rows(db, all).unwrap()), before, "{what}");
        assert_eq!(db.count_rows("d").unwrap(), 10, "{what}");
        db.set_memory_limit(Some(100_000));
    };
    db.set_memory_limit(Some(100_000));
    for sql in [
        "UPDATE t SET k = k + 1",
        "DELETE FROM t",
        "DELETE FROM t WHERE id < 5000",
        "INSERT INTO d SELECT id, pad FROM t",
        "CREATE INDEX t_pad ON t (pad)",
        "CREATE UNIQUE INDEX t_pad ON t (pad)",
        "ALTER TABLE t DROP COLUMN k",
    ] {
        assert_limited(db.execute(sql), sql);
        assert_eq!(db.index_names(), ["t_name"], "{sql}");
        same(&mut db, sql);
    }
    let big = vec![vec![Value::Integer(1), Value::Text("x".repeat(200_000))]];
    assert_limited(db.bulk_insert("d", big.clone()), "bulk_insert");
    assert_limited(db.insert_batch("d", big), "insert_batch");
    same(&mut db, "insert");

    // The rows of a transaction add up, and it can still commit what fitted.
    db.begin().unwrap();
    let row = |i: i64| vec![Value::Integer(i), Value::Text("y".repeat(1000))];
    let fitted = (0..).take_while(|&i| db.insert_row("d", row(i)).is_ok()).count();
    assert!((5..50).contains(&fitted), "{fitted}");
    assert_limited(db.insert_row("d", row(0)), "transaction");
    db.savepoint("s").unwrap_err();
    db.commit().unwrap();
    assert_eq!(db.count_rows("d").unwrap(), 10 + fitted as u64);

    // A rollback returns the memory. So does each savepoint.
    db.checkpoint().unwrap();
    db.begin().unwrap();
    for _ in 0..50 {
        db.savepoint("s").unwrap();
        for i in 0..5 {
            db.insert_row("d", row(i)).unwrap();
        }
        db.rollback_to_savepoint("s").unwrap();
        db.release_savepoint("s").unwrap();
    }
    db.rollback().unwrap();

    drop(db);
    let db = dir.open(1);
    assert_eq!(db.count_rows("t").unwrap(), ROWS as u64);
    assert_eq!(db.count_rows("d").unwrap(), 10 + fitted as u64);
}

#[test]
fn small_commits_keep_working_under_a_limit() {
    let dir = TempDir::new("commits");
    let mut db = dir.open(1);
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, pad TEXT)").unwrap();
    db.set_memory_limit(Some(200_000));
    // 2 MB in total. The WAL reaches the limit many times, long before `auto_checkpoint_rows`.
    for i in 0..1000 {
        db.insert_row("t", vec![Value::Integer(i), Value::Text(format!("{i:02000}"))]).unwrap();
    }
    assert_eq!(rows(&mut db, "SELECT COUNT(*) FROM t").unwrap()[0][0].to_string(), "1000");
}

#[test]
fn vacuum_and_files_stay_within_the_limit() {
    let dir = TempDir::new("files");
    let mut db = dir.open(2);
    fill(&mut db);
    let export = |db: &mut Database, table: &str| {
        let mut out = Vec::new();
        export_csv(db, table, &mut out, &CsvOptions::default()).map(|_| out)
    };
    let expected = export(&mut db, "t").unwrap();
    let csv = dir.0.join("t.csv");
    std::fs::write(&csv, &expected).unwrap();

    // About a third of the decoded table.
    db.set_memory_limit(Some(600_000));
    assert_eq!(export(&mut db, "t").unwrap(), expected);
    import_csv(&mut db, &csv, "copy", &CsvOptions::default()).unwrap();
    assert_eq!(export(&mut db, "copy").unwrap(), expected);
    db.execute("DELETE FROM copy WHERE id >= 100 AND id < 200; VACUUM t SORT BY k, id;").unwrap();
    assert_eq!(db.count_rows("copy").unwrap(), ROWS as u64 - 100);
    db.set_memory_limit(None);
    let sorted = rows(&mut db, "SELECT k, id FROM t").unwrap();
    assert!(sorted.windows(2).all(|w| w[0][0].sql_cmp(&w[1][0]).is_le()));
    assert_eq!(sorted.len(), ROWS as usize);

    // One page or one row above the limit is an error, and an import leaves nothing behind.
    db.set_memory_limit(Some(10_000));
    assert_limited(export(&mut db, "t"), "export");
    assert_limited(db.execute("VACUUM"), "VACUUM");
    std::fs::write(&csv, format!("a\n1\n{}\n", "z".repeat(20_000))).unwrap();
    assert_limited(import_csv(&mut db, &csv, "wide", &CsvOptions::default()), "import");
    assert!(db.table_schema("wide").is_none());
    assert!(!db.in_transaction());
    db.set_memory_limit(None);
    assert_eq!(rows(&mut db, "SELECT k, id FROM t").unwrap().len(), ROWS as usize);
}

#[test]
fn the_setting_works_in_sql_and_on_shared_connections() {
    let dir = TempDir::new("setting");
    let mut db = dir.open(1);
    fill(&mut db);
    let get = |db: &mut Database| rows(db, "PRAGMA memory_limit").unwrap()[0][0].to_string();
    assert_eq!(get(&mut db), "0");
    db.execute("SET memory_limit = '64KB'").unwrap();
    assert_eq!(get(&mut db), "65536");
    assert_limited(db.execute("SELECT * FROM t"), "SELECT");
    assert!(db.execute("PRAGMA memory_limit = lots").is_err());
    db.execute("PRAGMA memory_limit = 0").unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM t").unwrap().len(), ROWS as usize);
    drop(db);

    let shared = SharedDatabase::open(dir.0.join("t.sqdb")).unwrap();
    let mut conn = shared.connect();
    conn.execute("SET memory_limit = 100000").unwrap();
    assert_limited(conn.execute("SELECT * FROM t"), "shared SELECT");
    assert_limited(conn.execute("UPDATE t SET k = 1"), "shared UPDATE");
    conn.execute("UPDATE t SET k = 77 WHERE id = 3; SET memory_limit = 0;").unwrap();
    let res = conn.execute("SELECT COUNT(*) FROM t WHERE k = 77").unwrap();
    assert!(matches!(&res[0], QueryResult::Rows { rows, .. } if rows[0][0].to_string() == "1"));
}

#[test]
fn a_reopen_restores_committed_rows_above_the_limit() {
    let dir = TempDir::new("reopen");
    let mut db = dir.open(1);
    fill(&mut db);
    db.execute("DROP INDEX t_name; CREATE INDEX t_pad ON t (pad);").unwrap();
    // A copy of the files is what a killed process leaves behind.
    let copy = dir.0.join("copy.sqdb");
    std::fs::copy(dir.0.join("t.sqdb"), &copy).unwrap();
    std::fs::copy(dir.0.join("t.sqdb-wal"), dir.0.join("copy.sqdb-wal")).unwrap();
    let opts = DbOptions { memory_limit: Some(100_000), ..DbOptions::default() };
    let mut db = Database::open_with_options(&copy, opts).unwrap();
    assert_eq!(db.index_names(), ["t_pad"]);
    assert_limited(db.checkpoint(), "checkpoint");
    db.set_memory_limit(None);
    db.checkpoint().unwrap();
}

#[test]
fn a_failed_import_gives_its_memory_back() {
    let dir = TempDir::new("failed_import");
    let mut db = dir.open(1);
    db.execute("CREATE TABLE t (id INTEGER, pad TEXT)").unwrap();
    db.set_memory_limit(Some(1_000_000));
    let csv = dir.0.join("bad.csv");
    let good: String = (0..200).map(|i| format!("{i},{}\n", "p".repeat(100))).collect();
    std::fs::write(&csv, format!("id,pad\n{good}not a number,x\n")).unwrap();
    for _ in 0..40 {
        let err = import_csv(&mut db, &csv, "t", &CsvOptions::default()).unwrap_err();
        assert!(!matches!(err, Error::MemoryLimit(_)), "{err}");
    }
    std::fs::write(&csv, format!("id,pad\n{good}")).unwrap();
    import_csv(&mut db, &csv, "t", &CsvOptions::default()).unwrap();
    assert_eq!(db.count_rows("t").unwrap(), 200);
}

#[test]
fn vacuum_ends_pages_by_bytes() {
    let dir = TempDir::new("vacuum_pages");
    let mut db = dir.open(2);
    fill(&mut db);
    let all = "SELECT * FROM t ORDER BY id";
    let expected = format!("{:?}", rows(&mut db, all).unwrap());
    let pages = |db: &Database| db.stats().unwrap().tables.iter().map(|t| t.page_count).max().unwrap();
    db.vacuum().unwrap();
    assert_eq!(pages(&db), 24);
    // An eighth of the limit is less than the 256 rows of a full page.
    db.set_memory_limit(Some(300_000));
    db.vacuum().unwrap();
    assert!(pages(&db) > 24, "{}", pages(&db));
    db.set_memory_limit(None);
    assert_eq!(format!("{:?}", rows(&mut db, all).unwrap()), expected);
    assert_eq!(rows(&mut db, "SELECT id FROM t WHERE name = 'name17'").unwrap().len(), 1);
}
