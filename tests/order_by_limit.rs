//! `ORDER BY` with `LIMIT` separates the first rows from the others before it sorts them. The same
//! query without `LIMIT` sorts everything, so a part of its rows is the reference.

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult, SharedDatabase};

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
        "squishdb_order_limit_{}_{}_{}.sqdb",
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

const LIMITS: &[(usize, usize)] = &[
    (0, 0),
    (1, 0),
    (7, 0),
    (10, 3),
    (5, 1000),
    (1000, 2),
    (0, 4),
    (usize::MAX >> 1, 1),
];

/// Queries whose rows have only one valid order, or that read rows in the order of the scan.
const QUERIES: &[&str] = &[
    // Typed GROUP BY. Its groups have no fixed order, so the key decides ties.
    "SELECT u, COUNT(*) AS c FROM t GROUP BY u ORDER BY c DESC, u",
    "SELECT i, COUNT(*), SUM(id) FROM t GROUP BY i ORDER BY i",
    "SELECT i, COUNT(*), SUM(id) FROM t GROUP BY i ORDER BY i DESC",
    "SELECT COUNT(*) AS c FROM t GROUP BY u ORDER BY u",
    "SELECT u, u, MAX(big) AS m, MAX(big) FROM t GROUP BY u ORDER BY m DESC, u",
    "SELECT u, MIN(r) AS m FROM t GROUP BY u ORDER BY m, u DESC",
    "SELECT u, AVG(i) AS a FROM t GROUP BY u ORDER BY a DESC, u",
    "SELECT big, d, COUNT(*) AS c FROM t GROUP BY big, d ORDER BY c DESC, big DESC, d",
    "SELECT u, COUNT(*) AS c FROM t GROUP BY u HAVING c > 0 ORDER BY u DESC",
    "SELECT i, COUNT(*) AS c FROM t GROUP BY i HAVING i <> 1 ORDER BY c, i",
    "SELECT later, COUNT(*) AS c FROM t GROUP BY later HAVING c >= 1000 ORDER BY later",
    "SELECT COUNT(*) AS c FROM t ORDER BY c",
    // Row path. Equal rows keep the order of the scan.
    "SELECT id, i FROM t ORDER BY i",
    "SELECT id, big, r FROM t ORDER BY big DESC, r",
    "SELECT id, r FROM t WHERE id > 40 ORDER BY r DESC",
    "SELECT * FROM t ORDER BY d, b DESC",
    "SELECT DISTINCT d, gap FROM t ORDER BY gap",
    "SELECT id FROM t ORDER BY 1 = 1",
    "SELECT id, -i AS n FROM t ORDER BY n",
    "SELECT -i AS k, COUNT(*) FROM t GROUP BY -i ORDER BY k",
    "SELECT a.id, b.id FROM t AS a JOIN t AS b ON a.id = b.i ORDER BY a.d",
    "SELECT id FROM t",
];

fn check(db: &mut Database, query: &str) -> usize {
    let (_, all) = run(db, query).unwrap();
    for &(limit, offset) in LIMITS {
        let sql = format!("{query} LIMIT {limit} OFFSET {offset}");
        let (_, got) = run(db, &sql).unwrap();
        let want: Vec<_> = all.iter().skip(offset).take(limit).collect();
        // Debug keeps -0.0, NaN and the type of each value.
        assert_eq!(format!("{got:?}"), format!("{want:?}"), "{sql}");
    }
    all.len()
}

#[test]
fn a_limit_returns_the_first_rows_of_the_full_order() {
    for (workers, memory_limit) in [(1, None), (3, None), (3, Some(32 << 20))] {
        let name = format!("limits_{}", memory_limit.is_some());
        let (mut db, _file) = open(&name, workers, memory_limit);
        fill(&mut db);
        for step in [
            "",
            "BEGIN; DELETE FROM t WHERE i = 2; UPDATE t SET d = 'mine', u = NULL WHERE id > 440",
        ] {
            db.execute(step).unwrap();
            let rows: usize = QUERIES.iter().map(|query| check(&mut db, query)).sum();
            assert!(rows > 4000, "{rows}");
        }
        db.execute("ROLLBACK; DELETE FROM t").unwrap();
        for query in QUERIES {
            check(&mut db, query);
        }
    }
}

#[test]
fn grouped_queries_match_the_row_path() {
    let (mut db, _file) = open("groups", 3, None);
    fill(&mut db);
    let mut kept = 0;
    for having in [
        "",
        "HAVING c > 1",
        "HAVING c <> 1",
        "HAVING c <= 1",
        "HAVING c < 0",
        "HAVING u >= 'https://example.org/5'",
        "HAVING u = 'https://example.org/9'",
        "HAVING c = NULL",
    ] {
        for order in ["c DESC, u", "u", "u DESC", "m, u", "s DESC, u DESC"] {
            for limit in ["", "LIMIT 9", "LIMIT 4 OFFSET 6", "LIMIT 0"] {
                let query = format!(
                    "SELECT u, COUNT(*) AS c, MAX(big) AS m, SUM(i) AS s FROM t GROUP BY u {having} ORDER BY {order} {limit}"
                );
                let reference = query.replace("FROM t", "FROM (SELECT * FROM t) AS t");
                let (got, want) = (
                    run(&mut db, &query).unwrap(),
                    run(&mut db, &reference).unwrap(),
                );
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{query}");
                kept += got.1.len();
            }
        }
    }
    assert!(kept > 5000, "{kept}");
}

#[test]
fn groups_with_equal_sort_keys_fill_the_limit() {
    let (mut db, _file) = open("ties", 1, None);
    fill(&mut db);
    let (_, all) = run(
        &mut db,
        "SELECT u, COUNT(*) AS c FROM t GROUP BY u ORDER BY c DESC",
    )
    .unwrap();
    let (_, some) = run(
        &mut db,
        "SELECT u, COUNT(*) AS c FROM t GROUP BY u ORDER BY c DESC LIMIT 20",
    )
    .unwrap();
    let counts = |rows: &[Vec<Value>]| {
        rows.iter()
            .map(|r| format!("{:?}", r[1]))
            .collect::<Vec<_>>()
    };
    assert_eq!(counts(&some), counts(&all)[..20]);
    let mut keys: Vec<String> = some.iter().map(|r| format!("{:?}", r[0])).collect();
    keys.sort();
    keys.dedup();
    assert_eq!(keys.len(), 20);
}

#[test]
fn a_snapshot_keeps_its_order() {
    let file = TempDb(std::env::temp_dir().join(format!(
        "squishdb_order_limit_mvcc_{}.sqdb",
        std::process::id()
    )));
    let shared = SharedDatabase::open_with_options(
        &file.0,
        DbOptions {
            page_rows: 32,
            ..Default::default()
        },
    )
    .unwrap();
    let mut writer = shared.connect();
    writer
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER)")
        .unwrap();
    for id in 0..100 {
        writer
            .execute(&format!("INSERT INTO t VALUES ({id}, {})", id % 40))
            .unwrap();
    }
    let sql = "SELECT g, COUNT(*) AS c FROM t GROUP BY g ORDER BY c DESC, g DESC LIMIT 3";
    let mut reader = shared.connect();
    reader.execute("BEGIN").unwrap();
    let before = format!("{:?}", reader.execute(sql).unwrap());
    writer.execute("DELETE FROM t WHERE g IN (18, 19)").unwrap();
    assert_eq!(format!("{:?}", reader.execute(sql).unwrap()), before);
    assert_ne!(format!("{:?}", writer.execute(sql).unwrap()), before);
}
