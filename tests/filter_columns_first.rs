//! A scan reads the columns of its filter first and the others only for pages with a match. A
//! derived table reads whole rows before it filters, so it is the reference.

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

struct TempDb(std::path::PathBuf);

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", self.0.display(), suffix));
        }
    }
}

fn open(name: &str, workers: usize, memory_limit: Option<usize>) -> (Database, TempDb) {
    let file = format!(
        "squishdb_filter_first_{}_{}_{}.sqdb",
        name,
        workers,
        std::process::id()
    );
    let file = TempDb(std::env::temp_dir().join(file));
    let opts = DbOptions {
        page_rows: 32,
        parallel_workers: workers,
        memory_limit,
        ..Default::default()
    };
    (Database::open_with_options(&file.0, opts).unwrap(), file)
}

fn run(db: &mut Database, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    match db.execute(sql).map_err(|e| e.to_string())?.pop() {
        Some(QueryResult::Rows { columns, rows, .. }) => Ok((columns, rows)),
        other => panic!("Expected rows for `{sql}`, got {other:?}"),
    }
}

/// Compares a query that reads `FROM t` with the same query over a derived table. Rows must be
/// equal and in the same order. Returns the row count, or `None` if both fail.
fn check(db: &mut Database, query: &str) -> Option<usize> {
    let reference = query.replace("FROM t", "FROM (SELECT * FROM t) AS t");
    assert_ne!(query, reference);
    let (got, want) = (run(db, query), run(db, &reference));
    // Debug keeps -0.0, NaN and the type of each value.
    assert_eq!(format!("{got:?}"), format!("{want:?}"), "{query}");
    got.ok().map(|(_, rows)| rows.len())
}

/// Pages with NULLs and without, from before and after ALTER TABLE, with deleted rows.
fn fill(db: &mut Database) {
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, big INTEGER, r REAL, d TEXT, u TEXT, b BLOB)").unwrap();
    let reals = [0.0, -0.0, f64::NAN, f64::INFINITY, -2.5, 0.1];
    let bigs = [i64::MIN, i64::MAX, 1 << 53, (1 << 53) + 1, -1, 0];
    let texts = ["", "a", "A", "Google", "3", "\u{e9}"];
    let row = |k: i64| {
        let n = (k * 7919 % 10_007) as usize;
        // The first 128 rows have no NULL.
        let null = |every: usize, v: Value| {
            if k >= 128 && n % every == 0 {
                Value::Null
            } else {
                v
            }
        };
        vec![
            Value::Integer(k),
            null(5, Value::Integer(n as i64 % 9 - 3)),
            null(6, Value::Integer(bigs[n % 6])),
            null(7, Value::Real(reals[n / 6 % 6])),
            null(8, Value::Text(texts[n / 7 % 6].into())),
            null(9, Value::Text(format!("https://example.org/{n}"))),
            null(4, Value::Blob(vec![n as u8])),
        ]
    };
    db.bulk_insert("t", (0..320).map(row).collect()).unwrap();
    db.execute("ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7; ALTER TABLE t ADD COLUMN gap TEXT DEFAULT 'none'").unwrap();
    let late = (320..480).map(|k| {
        let more = [
            Value::Integer(k % 3),
            if k % 5 == 0 {
                Value::Null
            } else {
                Value::Text(format!("g{}", k % 2))
            },
        ];
        row(k).into_iter().chain(more).collect()
    });
    db.bulk_insert("t", late.collect()).unwrap();
    db.execute("DELETE FROM t WHERE id BETWEEN 64 AND 95 OR id = 3 OR id = 470")
        .unwrap();
    db.execute("UPDATE t SET d = 'updated', i = 1 WHERE id BETWEEN 300 AND 330")
        .unwrap();
    db.execute("INSERT INTO t (id, i, r, d) VALUES (9000, 1, -0.0, 'a'), (9001, NULL, NULL, NULL)")
        .unwrap();
}

const FILTERS: &[&str] = &[
    "i <> 0",
    "i = 100",
    "i < 2.5",
    "i IS NULL",
    "i IS NOT NULL",
    "NOT i > 1",
    "i IN (1, NULL)",
    "i NOT IN (1, 2)",
    "i > 1 OR d = 'a'",
    "i <> 1 AND r > 0",
    "big <> 9223372036854775807",
    "big = 9007199254740993",
    "r <> 0.0",
    "r = -0.0",
    "r > 0",
    "d = 'a'",
    "d <> ''",
    "d LIKE '%G%'",
    "d IS NULL",
    "d",
    "d = 3",
    "d > 'A' AND d <> 'a'",
    "u LIKE '%1%'",
    "u = 'x'",
    "later <> 7",
    "later = 7",
    "gap = 'none'",
    "gap <> 'g1'",
    "gap IS NULL",
    "b IS NULL",
    "id <> 5",
    "id + 0 = 200",
    "id > 300 AND i <> 1",
    "i = later",
    "1 = 1",
    "1 = 0",
    "NULL",
    "CASE WHEN i > 0 THEN d = 'a' ELSE big END",
    "big / 2 > 0",
    "i BETWEEN -1 AND 2 AND later = 7",
    "i NOT BETWEEN -1 AND 2",
    "d IN ('a', 'A') OR r > 0",
    "NOT (i > 0 OR d = 'a')",
    "t.i > 0 AND T.D <> 'a'",
    "r BETWEEN 0 AND 1 AND 1",
    "big + 1 > 0 AND big < 5",
    "big < 5 OR big + 1 > 0",
    "id < 9500 OR big + 1 > 0",
    "other.i = 1",
    "missing = 1",
    "-d = 1",
];

const QUERIES: &[&str] = &[
    "SELECT * FROM t WHERE {}",
    "SELECT id FROM t WHERE {}",
    "SELECT d, u FROM t WHERE {}",
    "SELECT i, r, i FROM t WHERE {} LIMIT 5",
    "SELECT u FROM t WHERE {} ORDER BY r, id LIMIT 7 OFFSET 2",
    "SELECT 1 FROM t WHERE {}",
    "SELECT DISTINCT later, gap FROM t WHERE {}",
    "SELECT b, COUNT(*), MAX(u) FROM t WHERE {} GROUP BY b ORDER BY b",
    "SELECT id, ROW_NUMBER() OVER (PARTITION BY d ORDER BY id) FROM t WHERE {}",
];

#[test]
fn filters_match_a_scan_of_whole_rows() {
    for workers in [1, 3] {
        let (mut db, _file) = open("filters", workers, None);
        fill(&mut db);
        let (mut filled, mut failed) = (0, 0);
        for step in [
            "",
            "BEGIN; DELETE FROM t WHERE i = 2; UPDATE t SET d = 'mine' WHERE id = 200",
        ] {
            db.execute(step).unwrap();
            for filter in FILTERS {
                for query in QUERIES {
                    match check(&mut db, &query.replace("{}", filter)) {
                        Some(rows) => filled += usize::from(rows > 0),
                        None => failed += 1,
                    }
                }
            }
        }
        assert!(
            filled > 400 && failed == 72,
            "{filled} queries with rows, {failed} errors"
        );
        db.execute("ROLLBACK; DELETE FROM t").unwrap();
        assert_eq!(check(&mut db, "SELECT * FROM t WHERE i <> 0"), Some(0));
    }
}

#[test]
fn filters_of_joined_tables_match_whole_rows() {
    for workers in [1, 3] {
        let (mut db, _file) = open("joined", workers, None);
        fill(&mut db);
        for filter in FILTERS.iter().filter(|f| !f.contains("t.")) {
            let on = filter.replace("i ", "a.i ").replace("big", "a.big").replace("r ", "a.r ");
            for query in [
                format!("SELECT a.id, b.u FROM t AS a JOIN t AS b ON a.id = b.id AND b.d <> 'a' WHERE {on} ORDER BY a.id"),
                format!("SELECT a.id, b.u FROM t AS b LEFT JOIN t AS a ON a.id = b.id AND {on} ORDER BY b.id"),
            ] {
                let reference = query.replace("t AS a", "(SELECT * FROM t) AS a").replace("t AS b", "(SELECT * FROM t) AS b");
                let (got, want) = (run(&mut db, &query), run(&mut db, &reference));
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{query}");
            }
        }
    }
}

#[test]
fn rowid_in_the_filter_is_read_for_every_row() {
    for workers in [1, 3] {
        let (mut db, _file) = open("rowid", workers, None);
        fill(&mut db);
        // `id` is the rowid. `d` alone has few distinct values.
        for filter in [
            "d = 'a' OR {} = 200",
            "{} <> 7 AND d <> 'a'",
            "{} + 0 > 250",
            "d LIKE 'g%' AND {} / 2 * 2 = {}",
        ] {
            let by = |name: &str| {
                format!(
                    "SELECT id, rowid, u FROM t WHERE {}",
                    filter.replace("{}", name)
                )
            };
            let (rowid, id) = (
                run(&mut db, &by("rowid")).unwrap(),
                run(&mut db, &by("id")).unwrap(),
            );
            assert!(id.1.len() > 10);
            assert_eq!(format!("{rowid:?}"), format!("{id:?}"), "{filter}");
        }
    }
}

#[test]
fn the_first_failing_row_decides_the_error() {
    for workers in [1, 3] {
        let (mut db, _file) = open("errors", workers, None);
        fill(&mut db);
        assert_eq!(check(&mut db, "SELECT u FROM t WHERE big / -1 > 0"), None);
        assert_eq!(
            check(&mut db, "SELECT u FROM t WHERE i = 100 AND big / -1 > 0"),
            Some(0)
        );
    }
}

#[test]
fn rows_without_a_match_do_not_count_against_the_memory_limit() {
    for workers in [1, 3] {
        let (mut db, _file) = open("memory", workers, Some(1 << 20));
        db.execute("CREATE TABLE t (id INTEGER, body TEXT)")
            .unwrap();
        for part in 0..8 {
            let row = |i: i64| vec![Value::Integer(i), Value::Text(format!("{i:0>1000}"))];
            db.bulk_insert("t", (part * 400..(part + 1) * 400).map(row).collect())
                .unwrap();
        }
        let rows = run(&mut db, "SELECT body FROM t WHERE id + 0 = 3000")
            .unwrap()
            .1;
        assert_eq!(rows.len(), 1);
        assert!(run(&mut db, "SELECT body FROM t WHERE id + 0 >= 0").is_err());
    }
}

/// Zone maps leave one, two or six of 15 pages, with deleted rows, added columns and rows in the
/// buffer. An index lookup fills the row cache before the second round.
#[test]
fn few_pages_match_a_scan_of_whole_rows() {
    for workers in [1, 3] {
        let (mut db, _file) = open("few", workers, None);
        fill(&mut db);
        let mut filled = 0;
        for step in ["CHECKPOINT", "CREATE INDEX by_text ON t (u)"] {
            db.execute(step).unwrap();
            assert_eq!(check(&mut db, "SELECT * FROM t WHERE u = 'https://example.org/7919'"), Some(1));
            for filter in FILTERS {
                for range in ["id < 30", "id BETWEEN 60 AND 100", "id > 310"] {
                    let filter = format!("{range} AND ({filter})");
                    filled += check(&mut db, &format!("SELECT * FROM t WHERE {filter}")).unwrap_or(0);
                    check(&mut db, &format!("SELECT u, id FROM t WHERE {filter}"));
                    let by_rowid = run(&mut db, &format!("SELECT ROWID, i FROM t WHERE {filter}"));
                    assert_eq!(format!("{:?}", by_rowid.map(|r| r.1)), format!("{:?}", run(&mut db, &format!("SELECT id, i FROM t WHERE {filter}")).map(|r| r.1)));
                }
            }
        }
        assert!(filled > 5000, "{filled}");
    }
}
