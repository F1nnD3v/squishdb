//! Scans keep decompressed column chunks between queries. `FROM (SELECT * FROM t) AS t` reads the
//! file every time, so it is the reference after each change to the table.

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult, SharedDatabase};

struct TempDb(std::path::PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        TempDb(std::env::temp_dir().join(format!("squishdb_chunks_{name}_{}.sqdb", std::process::id())))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", self.0.display(), suffix));
        }
    }
}

fn options(workers: usize, memory_limit: Option<usize>) -> DbOptions {
    DbOptions { page_rows: 32, parallel_workers: workers, memory_limit, ..Default::default() }
}

type Run<'a> = &'a mut dyn FnMut(&str) -> Vec<QueryResult>;

fn rows(run: Run, sql: &str) -> Vec<Vec<Value>> {
    match run(sql).pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("Expected rows for `{sql}`, got {other:?}"),
    }
}

/// Runs each query twice, so that the second one finds the chunks of the first.
fn check(run: Run, when: &str) {
    for query in [
        "SELECT COUNT(*), SUM(i), MIN(r), MAX(r), COUNT(s), MIN(id), MAX(id) FROM t",
        "SELECT SUM(i * 2 + 1), AVG(r + i) FROM t WHERE r > 3",
        "SELECT s, COUNT(*), SUM(i), AVG(r) FROM t GROUP BY s ORDER BY s",
        "SELECT i, r, s FROM t WHERE i > 40 ORDER BY id",
        "SELECT id, i, s FROM t ORDER BY r DESC, id LIMIT 9",
        "SELECT t.s, COUNT(*), SUM(u.i) FROM t JOIN t AS u ON t.i = u.id GROUP BY t.s ORDER BY t.s",
    ] {
        let reference = query.replace("FROM t", "FROM (SELECT * FROM t) AS t").replace("JOIN t AS u", "JOIN (SELECT * FROM t) AS u");
        let expected = format!("{:?}", rows(run, &reference));
        for _ in 0..2 {
            assert_eq!(format!("{:?}", rows(run, query)), expected, "{when}: {query}");
        }
    }
}

fn insert(from: i64, to: i64) -> String {
    let row = |k: i64| {
        let text = if k % 7 == 0 { "NULL".into() } else { format!("'s{}'", k % 5) };
        let real = if k % 11 == 0 { "NULL".into() } else { format!("{}.25", k * 31 % 17) };
        format!("({k}, {}, {real}, {text})", k * 7919 % 101)
    };
    format!("INSERT INTO t (id, i, r, s) VALUES {}", (from..to).map(row).collect::<Vec<_>>().join(", "))
}

const CREATE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, r REAL, s TEXT)";

#[test]
fn a_changed_table_never_uses_old_chunks() {
    let limits = [(4, None), (1, None), (4, Some(4 << 20))];
    for (n, (workers, limit)) in limits.into_iter().enumerate() {
        let file = TempDb::new(&format!("change{n}"));
        let mut db = Database::open_with_options(&file.0, options(workers, limit)).unwrap();
        let mut step = |sql: &str| {
            let mut run = |sql: &str| db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            run(sql);
            check(&mut run, sql);
        };
        step(CREATE);
        step(&insert(0, 400));
        for sql in [
            "CHECKPOINT",
            "UPDATE t SET i = i + 1, s = 'new' WHERE i < 35",
            "CHECKPOINT",
            "DELETE FROM t WHERE id BETWEEN 50 AND 90 OR i = 60",
            "CHECKPOINT",
            "BEGIN",
            "UPDATE t SET i = 100 - i",
            "ROLLBACK",
            "BEGIN",
            "UPDATE t SET r = 4.5 WHERE i > 50",
            "COMMIT",
            "VACUUM",
            "ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7",
            "DELETE FROM t",
            "CHECKPOINT",
            "DROP TABLE t; CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, r REAL, i INTEGER)",
        ] {
            step(sql);
        }
        // The same ids and page numbers as in the first table, with the columns in another order.
        step(&insert(0, 400));
        step("CHECKPOINT");
        step("VACUUM");
    }
}

#[test]
fn an_added_column_has_its_default_in_old_pages() {
    let file = TempDb::new("alter");
    let mut db = Database::open_with_options(&file.0, options(4, None)).unwrap();
    for sql in [CREATE, &insert(0, 320), "CHECKPOINT", "ALTER TABLE t ADD COLUMN a INTEGER DEFAULT 7", "ALTER TABLE t ADD COLUMN b TEXT"] {
        db.execute(sql).unwrap();
    }
    let mut run = |sql: &str| db.execute(sql).unwrap();
    for _ in 0..2 {
        let found = rows(&mut run, "SELECT SUM(a), COUNT(a), COUNT(b), COUNT(*) FROM t");
        assert_eq!(format!("{found:?}"), "[[Integer(2240), Integer(320), Integer(0), Integer(320)]]");
    }
}

#[test]
fn another_handle_may_replace_the_pages() {
    let file = TempDb::new("handles");
    let open = || SharedDatabase::open_with_options(&file.0, options(4, None)).unwrap();
    let (mut reader, mut writer) = (open().connect(), open().connect());
    for sql in [
        CREATE,
        &insert(0, 400),
        "CHECKPOINT",
        "UPDATE t SET i = i + 1000 WHERE i < 50",
        "CHECKPOINT",
        "VACUUM",
        "DELETE FROM t WHERE id < 200",
        "VACUUM",
        &insert(0, 200),
        "CHECKPOINT",
    ] {
        writer.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        check(&mut |q| reader.execute(q).unwrap(), &format!("after {:.30}", sql));
    }
}

/// Tables with full, half and small pages take turns, so that a scan finds the column buffers of
/// another table with other types.
#[test]
fn column_buffers_of_another_table_do_not_change_a_result() {
    for (n, (workers, memory_limit)) in [(4, None), (1, Some(32 << 20))].into_iter().enumerate() {
        let files = [16384, 6000, 2500].map(|page_rows| (TempDb::new(&format!("buffers{n}_{page_rows}")), page_rows));
        for (file, page_rows) in &files {
            let mut db = Database::open_with_options(&file.0, DbOptions { page_rows: *page_rows, ..options(workers, memory_limit) }).unwrap();
            let mut run = |sql: &str| db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            run(CREATE);
            (0..20).for_each(|k| drop(run(&insert(k * 1000, k * 1000 + 1000))));
            run("CREATE TABLE other (id INTEGER PRIMARY KEY, a REAL, b REAL, c INTEGER)");
            run("INSERT INTO other SELECT id, r * 1.5, i / 7.0, i FROM t WHERE id < 9000");
            run("CHECKPOINT");
            run("DELETE FROM t WHERE id > 7000 AND id < 7100");
            run("INSERT INTO other VALUES (9000, NULL, 0.5, NULL)");
            let other = "SELECT c, COUNT(*), SUM(a * (1 - b)), SUM(a + c), AVG(b) FROM other WHERE b < 13 GROUP BY c ORDER BY c";
            let reference = format!("{:?}", rows(&mut run, &other.replace("FROM other", "FROM (SELECT * FROM other) AS other")));
            for _ in 0..2 {
                check(&mut run, "after another table");
                assert_eq!(format!("{:?}", rows(&mut run, other)), reference);
            }
        }
    }
}
