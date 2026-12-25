//! `WHERE id = ?` on an `INTEGER PRIMARY KEY` reads single columns. These tests compare it with
//! `WHERE id + 0 = ?`, which scans rows.

use std::path::PathBuf;

use squishdb::types::Value;
use squishdb::{Database, DbOptions, MvccConnection, QueryResult, SharedDatabase};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("squishdb_pk_lookup_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }
    fn file(&self) -> PathBuf {
        self.0.join("t.sqdb")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn options(page_rows: usize) -> DbOptions {
    DbOptions { page_rows, ..DbOptions::default() }
}

fn rows(res: Vec<QueryResult>) -> (Vec<String>, Vec<Vec<Value>>) {
    match res.into_iter().last().unwrap() {
        QueryResult::Rows { columns, rows } => (columns, rows),
        other => panic!("{other:?}"),
    }
}

fn plan(db: &mut Database, sql: &str) -> String {
    match db.execute(&format!("EXPLAIN {sql}")).unwrap().pop().unwrap() {
        QueryResult::Message(m) => m,
        other => panic!("{other:?}"),
    }
}

const PROJECTIONS: [&str; 5] = ["*", "b", "id", "rowid, c, a", "a AS x, a AS y"];

fn assert_same(mut run: impl FnMut(&str) -> Vec<QueryResult>, ids: impl IntoIterator<Item = i64>) {
    for id in ids {
        for cols in PROJECTIONS {
            let fast = rows(run(&format!("SELECT {cols} FROM t WHERE id = {id};")));
            let scan = rows(run(&format!("SELECT {cols} FROM t WHERE id + 0 = {id};")));
            assert_eq!(format!("{fast:?}"), format!("{scan:?}"), "id {id}, columns {cols}");
        }
    }
}

const DDL: &str = "CREATE TABLE t (a TEXT, id INTEGER PRIMARY KEY, b REAL, c BLOB)";
const DDL_WIDE: &str = "CREATE TABLE t (a TEXT, id INTEGER PRIMARY KEY, b REAL, c BLOB";

fn batch(ids: impl IntoIterator<Item = i64>) -> Vec<Vec<Value>> {
    ids.into_iter()
        .map(|i| {
            vec![
                if i % 7 == 0 { Value::Null } else { Value::Text(format!("name {i}")) },
                Value::Integer(i),
                Value::Real(i as f64 / 4.0),
                Value::Blob(i.to_le_bytes().to_vec()),
            ]
        })
        .collect()
}

#[test]
fn matches_a_scan_with_buffered_deleted_and_updated_rows() {
    let dir = TestDir::new("changes");
    let mut db = Database::open_with_options(dir.file(), options(16)).unwrap();
    db.execute(&format!("{DDL};")).unwrap();
    // Four pages with even ids from 0 to 126, then buffered rows.
    db.bulk_insert("t", batch((0..64).map(|i| i * 2))).unwrap();
    db.bulk_insert("t", batch([200, 201])).unwrap();
    let ids = || (-2..135).chain([200, 201, 202, i64::MAX]);
    assert_same(|q| db.execute(q).unwrap(), ids());

    let p = plan(&mut db, "SELECT b FROM t WHERE id = 40;");
    assert!(p.contains("POINT LOOKUP") && p.contains("zonemap=3") && p.contains("scanned=1"), "{p}");

    // Pages stay in the cache across each change.
    db.execute("DELETE FROM t WHERE id IN (0, 42, 201);").unwrap();
    db.execute("UPDATE t SET a = 'new', b = -1.5 WHERE id IN (2, 44, 200);").unwrap();
    db.execute("UPDATE t SET id = 43 WHERE id = 46;").unwrap();
    assert_same(|q| db.execute(q).unwrap(), ids());
    db.execute("BEGIN; UPDATE t SET a = 'gone' WHERE id = 60; DELETE FROM t WHERE id = 62;").unwrap();
    assert_same(|q| db.execute(q).unwrap(), [60, 62]);
    db.execute("ROLLBACK;").unwrap();
    assert_same(|q| db.execute(q).unwrap(), ids());
    db.checkpoint().unwrap();
    assert_same(|q| db.execute(q).unwrap(), ids());
    // Pages written before ALTER have no chunk for the new column.
    db.execute("ALTER TABLE t ADD COLUMN d INTEGER DEFAULT 9;").unwrap();
    assert_same(|q| db.execute(q).unwrap(), ids());
    let (_, got) = rows(db.execute("SELECT d, a FROM t WHERE id = 44;").unwrap());
    assert_eq!(format!("{got:?}"), format!("{:?}", [[Value::Integer(9), Value::Text("new".into())]]));
    drop(db);
    let mut db = Database::open_with_options(dir.file(), options(16)).unwrap();
    assert_same(|q| db.execute(q).unwrap(), ids());
}

#[test]
fn matches_a_scan_when_page_ranges_overlap() {
    // 32 pages, each with ids from the whole range. A cache of 4 pages takes the scan instead.
    for cache_pages in [64, 4] {
        let dir = TestDir::new(&format!("overlap_{cache_pages}"));
        let opts = DbOptions { cache_pages, ..options(16) };
        let mut db = Database::open_with_options(dir.file(), opts).unwrap();
        db.execute(&format!("{DDL};")).unwrap();
        db.bulk_insert("t", batch((0..512).map(|i| i * 205 % 512))).unwrap();
        db.execute("DELETE FROM t WHERE id = 300;").unwrap();
        let p = plan(&mut db, "SELECT b FROM t WHERE id = 301;");
        assert_eq!(p.contains("POINT LOOKUP"), cache_pages == 64, "{p}");
        assert_same(|q| db.execute(q).unwrap(), (0..520).step_by(13).chain([300]));
    }
}

#[test]
fn other_literals_and_limits_keep_their_results() {
    let dir = TestDir::new("literals");
    let mut db = Database::open_with_options(dir.file(), options(16)).unwrap();
    db.execute(&format!("{DDL};")).unwrap();
    db.bulk_insert("t", batch(1..=32)).unwrap();
    for (filter, limit, count) in [
        ("id = 5.0", "", 1),
        ("5 = id", "", 1),
        ("id = 5.5", "", 0),
        ("id = '5'", "", 0),
        ("id = NULL", "", 0),
        ("id = 5", " LIMIT 1", 1),
        ("id = 5", " LIMIT 0", 0),
        ("id = 5", " LIMIT 1 OFFSET 1", 0),
    ] {
        let sql = format!("SELECT a FROM t WHERE {filter}{limit};");
        assert_eq!(rows(db.execute(&sql).unwrap()).1.len(), count, "{sql}");
    }
}

#[test]
fn mvcc_snapshots_keep_their_rows() {
    let dir = TestDir::new("mvcc");
    let shared = SharedDatabase::open_with_options(dir.file(), options(16)).unwrap();
    let mut writer = shared.connect();
    writer.execute(&format!("{DDL};")).unwrap();
    let values: Vec<String> = (1..=40).map(|i| format!("('v{i}', {i}, {i}.5, NULL)")).collect();
    writer.execute(&format!("INSERT INTO t VALUES {};", values.join(", "))).unwrap();
    shared.checkpoint().unwrap();

    let name = |conn: &mut MvccConnection, id: i64| -> Vec<Vec<Value>> {
        rows(conn.execute(&format!("SELECT a FROM t WHERE id = {id};")).unwrap()).1
    };
    let mut reader = shared.connect();
    reader.begin().unwrap();
    let before: Vec<_> = (1..=42).map(|id| format!("{:?}", name(&mut reader, id))).collect();

    writer
        .execute("UPDATE t SET a = 'new' WHERE id = 3; DELETE FROM t WHERE id = 20; INSERT INTO t VALUES ('late', 41, 0.0, NULL);")
        .unwrap();
    for id in 1..=42 {
        assert_eq!(format!("{:?}", name(&mut reader, id)), before[id as usize - 1], "id {id}");
    }
    assert_same(|q| reader.execute(q).unwrap(), [3, 20, 41]);
    reader.commit().unwrap();

    assert_eq!(format!("{:?}", name(&mut reader, 3)), format!("{:?}", [[Value::Text("new".into())]]));
    assert!(name(&mut reader, 20).is_empty());
    assert_eq!(name(&mut reader, 41).len(), 1);
    assert_same(|q| reader.execute(q).unwrap(), 1..=42);
}

#[test]
fn a_wide_table_beyond_512_cached_columns_matches_a_scan() {
    let dir = TestDir::new("wide");
    let mut db = Database::open_with_options(dir.file(), options(16)).unwrap();
    let extra: String = (0..20).map(|c| format!(", c{c} {}", ["TEXT", "INTEGER"][c % 2])).collect();
    db.execute(&format!("{DDL_WIDE}{extra});")).unwrap();
    let row = |i: i64| {
        let text = move |c: i64| if (i + c) % 7 == 0 { Value::Null } else { Value::Text(format!("{i}-{c}")) };
        let extra = (0..20).map(move |c| if c % 2 == 0 { text(c) } else { Value::Integer(i * c) });
        [Value::Text(format!("name {i}")), Value::Integer(i), Value::Real(0.5), Value::Null].into_iter().chain(extra)
    };
    // 60 pages with 24 columns.
    db.bulk_insert("t", (0..960).map(|i| row(i).collect()).collect()).unwrap();
    let ids = || (0..960).step_by(7);
    let mut check = |sql: &str| {
        db.execute(sql).unwrap();
        // The second pass reads the cache.
        assert_same(|q| db.execute(q).unwrap(), ids().chain(ids()));
    };
    check("");
    check("UPDATE t SET c2 = 'new', c3 = -1 WHERE id IN (0, 14, 28, 700); DELETE FROM t WHERE id BETWEEN 100 AND 200;");
    check("ALTER TABLE t DROP COLUMN c5;");
    check("VACUUM;");
}
