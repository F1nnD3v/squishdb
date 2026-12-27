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

fn plan(db: &mut Database, sql: &str) -> String {
    match db.execute(&format!("EXPLAIN {sql}")).unwrap().pop() {
        Some(QueryResult::Message(m)) => m,
        other => panic!("Expected a plan for `{sql}`, got {other:?}"),
    }
}

const TOP: &str = "COLUMNAR SCAN + TOP";

/// Every filter, order and limit on `src/top_rows.rs` against the full sort of the row path.
#[test]
fn columnar_top_rows_match_the_row_path() {
    let filters = [
        "",
        "WHERE i > 0",
        "WHERE i <> 1 AND r < 1",
        "WHERE u LIKE '%7%'",
        "WHERE d IN ('a', 'A') OR big IS NULL",
        "WHERE id BETWEEN 60 AND 100",
        "WHERE gap IS NULL",
        "WHERE i * 2 > 1",
        "WHERE t.id < 0",
    ];
    let orders = [
        "id", "id DESC", "i", "i DESC", "big", "big DESC, r", "r", "r DESC, id DESC", "d, u DESC",
        "u", "u DESC", "b DESC", "later, gap DESC, i", "gap", "i, big, r, d, u", "r * 2.0, d",
        "i = 1 DESC", "t.d DESC", "x DESC", "CASE WHEN i > 0 THEN u END, id DESC",
    ];
    let mut top = 0;
    for (workers, memory_limit) in [(1, None), (4, None), (4, Some(32 << 20))] {
        let (mut db, _file) = open(&format!("top_{}", memory_limit.is_some()), workers, memory_limit);
        fill(&mut db);
        for step in ["", "BEGIN; DELETE FROM t WHERE i = 2; UPDATE t SET d = 'mine', u = NULL, r = 9 WHERE id > 440", "DELETE FROM t"] {
            db.execute(step).unwrap();
            for (n, filter) in filters.iter().enumerate() {
                for (m, order) in orders.iter().enumerate() {
                    let items = ["id, u AS x", "*, i AS x", "r, d AS x, id, 5, later", "i / 2 = 1, b AS x, gap"][(n + m) % 4];
                    let query = format!("SELECT {items} FROM t {filter} ORDER BY {order}");
                    let first = format!("{query} LIMIT 3");
                    let (columns, all) = run(&mut db, &query).unwrap();
                    assert_eq!(run(&mut db, &first).unwrap().0, columns, "{first}");
                    top += plan(&mut db, &first).contains(TOP) as usize;
                    for (limit, offset) in [(1, 0), (3, 0), (40, 0), (2, 35), (100, 300), (5, 1000)] {
                        let sql = format!("{query} LIMIT {limit} OFFSET {offset}");
                        let (_, got) = run(&mut db, &sql).unwrap();
                        let want: Vec<_> = all.iter().skip(offset).take(limit).collect();
                        assert_eq!(format!("{got:?}"), format!("{want:?}"), "workers {workers}, {step}: {sql}");
                    }
                }
            }
        }
    }
    assert!(top > 1000, "{top}");
}

#[test]
fn top_rows_fail_as_the_row_path_does() {
    let (mut db, _file) = open("top_errors", 4, None);
    db.execute("CREATE TABLE t (id INTEGER, k INTEGER, s TEXT)").unwrap();
    let k = |id: i64| if id == 900 { i64::MAX } else { id % 100 };
    let rows = (0..1000).map(|id| vec![Value::Integer(id), Value::Integer(k(id)), Value::Text(format!("s{id}"))]);
    db.bulk_insert("t", rows.collect()).unwrap();
    for sql in [
        // The row that fails is not in the result, and its page need not be read.
        "SELECT id, k + 1 FROM t ORDER BY id LIMIT 3",
        "SELECT id FROM t ORDER BY k * 2 LIMIT 3",
        "SELECT id FROM t WHERE k * 2 >= 0 ORDER BY id LIMIT 3",
        "SELECT id, -s FROM t ORDER BY id LIMIT 3",
        "SELECT nope FROM t ORDER BY id LIMIT 3",
        "SELECT id FROM t ORDER BY nope LIMIT 3",
        "SELECT id FROM t WHERE nope = 1 ORDER BY id LIMIT 3",
        // The label of `id + 1` is not a name.
        "SELECT id + 1 FROM t WHERE id < 800 ORDER BY expr LIMIT 3",
        "SELECT other.* FROM t ORDER BY id LIMIT 3",
    ] {
        let reference = sql.replace("FROM t", "FROM (SELECT * FROM t) AS t");
        let (got, want) = (run(&mut db, sql), run(&mut db, &reference));
        assert!(got.is_err(), "{sql}: {got:?}");
        assert_eq!(format!("{got:?}"), format!("{want:?}"), "{sql}");
    }
    for (sql, columnar) in [
        ("SELECT id FROM t WHERE k * 2 >= 0 AND id < 800 ORDER BY id LIMIT 3", true),
        ("SELECT id FROM t WHERE id < 800 ORDER BY k DESC, id DESC LIMIT 3", true),
        ("SELECT id, k AS id FROM t ORDER BY id DESC LIMIT 3", true),
        ("SELECT rowid, id FROM t ORDER BY id DESC LIMIT 3", false),
        ("SELECT id FROM t ORDER BY rowid DESC LIMIT 3", false),
        ("SELECT id, SUM(id) OVER (ORDER BY id) FROM t ORDER BY id DESC LIMIT 3", false),
        ("SELECT id FROM t AS a WHERE a.k = 5 ORDER BY a.id DESC LIMIT 3", true),
    ] {
        let full = run(&mut db, sql.strip_suffix(" LIMIT 3").unwrap()).unwrap();
        let got = run(&mut db, sql).unwrap();
        assert_eq!(got.0, full.0, "{sql}");
        assert_eq!(format!("{:?}", got.1), format!("{:?}", &full.1[..3]), "{sql}");
        assert_eq!(plan(&mut db, sql).contains(TOP), columnar, "{sql}");
    }
}

#[test]
fn top_rows_skip_pages_after_the_last_one() {
    let (mut db, _file) = open("top_skip", 1, None);
    db.execute("CREATE TABLE t (id INTEGER, back INTEGER, n INTEGER, r REAL)").unwrap();
    let null = |id: i64| if id == 700 { Value::Null } else { Value::Integer(id) };
    let real = |id: i64| Value::Real(if id == 700 { f64::NAN } else { -id as f64 });
    let row = |id| vec![Value::Integer(id), Value::Integer(-id), null(id), real(id)];
    db.bulk_insert("t", (0..960).map(row).collect()).unwrap();
    for (order, scanned) in [("id", 2), ("back DESC", 2), ("back", 30), ("n", 3), ("r DESC", 3)] {
        let sql = format!("SELECT id FROM t ORDER BY {order} LIMIT 4");
        let text = plan(&mut db, &sql);
        assert!(text.contains(&format!("| scanned={scanned} ")), "{order}: {text}");
    }
    let first = run(&mut db, "SELECT id FROM t ORDER BY n LIMIT 2").unwrap().1;
    assert_eq!(format!("{first:?}"), "[[Integer(700)], [Integer(0)]]");
    let first = run(&mut db, "SELECT id FROM t ORDER BY r DESC LIMIT 2").unwrap().1;
    assert_eq!(format!("{first:?}"), "[[Integer(700)], [Integer(0)]]");
}

#[test]
fn top_rows_need_little_memory() {
    let (mut db, _file) = open("top_memory", 2, Some(6 << 20));
    db.execute("CREATE TABLE t (id INTEGER, s TEXT)").unwrap();
    for part in 0..20 {
        let row = |i: i64| vec![Value::Integer((part * 1000 + i) * 7919 % 20_011), Value::Text(format!("{i:0>500}"))];
        db.bulk_insert("t", (0..1000).map(row).collect()).unwrap();
        db.checkpoint().unwrap();
    }
    assert!(run(&mut db, "SELECT id, s FROM t ORDER BY id").is_err());
    assert_eq!(run(&mut db, "SELECT id, s FROM t ORDER BY id LIMIT 10").unwrap().1.len(), 10);
}

#[test]
fn a_snapshot_keeps_its_top_rows() {
    let file = TempDb(std::env::temp_dir().join(format!("squishdb_top_mvcc_{}.sqdb", std::process::id())));
    let shared = SharedDatabase::open_with_options(&file.0, DbOptions { page_rows: 32, ..Default::default() }).unwrap();
    let mut writer = shared.connect();
    writer.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER)").unwrap();
    let values: Vec<String> = (0..300).map(|id| format!("({id}, {})", id % 40)).collect();
    writer.execute(&format!("INSERT INTO t VALUES {}", values.join(", "))).unwrap();
    let sql = "SELECT id, g FROM t ORDER BY g DESC, id LIMIT 5";
    let mut reader = shared.connect();
    reader.execute("BEGIN").unwrap();
    let before = format!("{:?}", reader.execute(sql).unwrap());
    writer.execute("DELETE FROM t WHERE g = 39").unwrap();
    writer.execute("INSERT INTO t VALUES (900, 77)").unwrap();
    assert_eq!(format!("{:?}", reader.execute(sql).unwrap()), before);
    assert!(format!("{:?}", writer.execute(sql).unwrap()).contains("77"));
}
