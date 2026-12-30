//! Aggregates that `src/aggregate.rs` runs over decoded columns, compared with the row path.
//!
//! `FROM (SELECT * FROM t) AS t` always takes the row path, so it is the reference. Results must
//! match bit for bit, in the same order.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::types::{Error, Value};
use squishdb::{Database, DbOptions, MvccConnection, QueryResult, SharedDatabase};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let file = format!(
            "squishdb_columnar_agg_{}_{}_{}.sqdb",
            name,
            std::process::id(),
            n
        );
        TempDb(std::env::temp_dir().join(file))
    }

    fn open(&self, page_rows: usize, workers: usize) -> Database {
        let opts = DbOptions {
            page_rows,
            parallel_workers: workers,
            ..Default::default()
        };
        Database::open_with_options(&self.0, opts).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in [
            "",
            "-wal",
            ".lock",
            "-mvcc.log",
            "-mvcc.commit.lock",
            "-mvcc.snap.lock",
        ] {
            let _ = std::fs::remove_file(format!("{}{}", self.0.display(), suffix));
        }
    }
}

fn run(db: &mut Database, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    match db.execute(sql).map_err(|e| e.to_string())?.pop() {
        Some(QueryResult::Rows { columns, rows, .. }) => Ok((columns, rows)),
        other => panic!("Expected rows for `{sql}`, got {other:?}"),
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    run(db, sql).unwrap_or_else(|e| panic!("{sql}\n{e}")).1
}

fn plan(db: &mut Database, sql: &str) -> String {
    match db.execute(&format!("EXPLAIN {sql}")).unwrap().pop() {
        Some(QueryResult::Message(m)) => m,
        other => panic!("Expected a plan for `{sql}`, got {other:?}"),
    }
}

fn is_columnar(db: &mut Database, sql: &str) -> bool {
    plan(db, sql).contains("COLUMNAR SCAN + HASH AGGREGATE")
}

fn same(a: &[Vec<Value>], b: &[Vec<Value>]) -> bool {
    let value = |a: &Value, b: &Value| match (a, b) {
        (Value::Real(a), Value::Real(b)) if a.is_nan() && b.is_nan() => true,
        _ => a.exact_eq(b),
    };
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| value(a, b)))
}

/// Runs `query`, which reads `FROM t`, on both paths. Returns false if it failed on both.
fn check(db: &mut Database, query: &str) -> bool {
    // The typed GROUP BY path in `src/vector.rs` returns groups in no fixed order.
    let typed = |r: Result<Vec<QueryResult>, Error>| matches!(&r.unwrap_or_default()[..], [QueryResult::Message(m)] if m.contains("VECTORIZED COLUMNAR SCAN"));
    if typed(db.execute(&format!("EXPLAIN {query}"))) {
        return run(db, query).is_ok();
    }
    assert_eq!(query.matches("FROM t").count(), 1, "{query}");
    let reference = query.replace("FROM t", "FROM (SELECT * FROM t) AS t");
    match (run(db, query), run(db, &reference)) {
        (Ok(got), Ok(want)) => {
            assert_eq!(got.0, want.0, "{query}");
            if !same(&got.1, &want.1) {
                let at = got
                    .1
                    .iter()
                    .zip(&want.1)
                    .position(|(a, b)| !same(&[a.clone()], &[b.clone()]));
                let at = at.unwrap_or(got.1.len().min(want.1.len()));
                panic!(
                    "{query}\nrows {} and {}, first difference at {at}\n  got {:?}\n want {:?}",
                    got.1.len(),
                    want.1.len(),
                    got.1.get(at),
                    want.1.get(at)
                );
            }
            true
        }
        (Err(got), Err(want)) => {
            assert_eq!(got, want, "{query}");
            false
        }
        (got, want) => panic!("{query}\n  got {got:?}\n want {want:?}"),
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ((z ^ (z >> 31)) % n as u64) as usize
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

/// `i` is small, `big` reaches both limits of i64, `r` has every special REAL, `d` has few texts,
/// `u` has mostly distinct ones and `n` is always NULL.
fn random_rows(rng: &mut Rng, first_id: i64, count: usize) -> Vec<Vec<Value>> {
    let reals = [
        0.0,
        -0.0,
        0.1,
        -2.5,
        1e308,
        -1e308,
        1e-320,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        3.0,
    ];
    let bigs = [
        i64::MIN,
        i64::MAX,
        i64::MIN + 1,
        1 << 53,
        (1 << 53) + 1,
        -1,
        0,
    ];
    let texts = [
        "",
        "a",
        "A",
        "Google",
        "x%y",
        "\u{e9}t\u{e9}",
        "\u{c9}T\u{c9}",
        "3",
    ];
    let null = |rng: &mut Rng, v: Value| if rng.below(8) == 0 { Value::Null } else { v };
    (0..count)
        .map(|k| {
            let i = Value::Integer(rng.below(12) as i64 - 4);
            let big = match rng.below(3) {
                0 => Value::Integer(bigs[rng.below(bigs.len())]),
                _ => Value::Integer(rng.below(1 << 40) as i64),
            };
            // Mostly plain numbers, or every sum would be NaN.
            let r = match rng.below(40) {
                0 => Value::Real(reals[rng.below(reals.len())]),
                1..=4 => Value::Real([0.0, -0.0][rng.below(2)]),
                _ => Value::Real(rng.below(1_000_000) as f64 / 7.0),
            };
            let d = Value::Text(texts[rng.below(texts.len())].into());
            let u = Value::Text(format!(
                "https://example.org/{}/Google?q={}",
                rng.below(50),
                rng.below(5000)
            ));
            let b = Value::Blob(vec![rng.below(4) as u8]);
            vec![
                Value::Integer(first_id + k as i64),
                null(rng, i),
                null(rng, big),
                null(rng, r),
                null(rng, d),
                null(rng, u),
                Value::Null,
                null(rng, b),
            ]
        })
        .collect()
}

/// Pages from before and after ALTER TABLE, deleted, updated and buffered rows.
fn mixed_table(db: &mut Database, rng: &mut Rng) {
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, big INTEGER, r REAL, d TEXT, u TEXT, n INTEGER, b BLOB)",
    )
    .unwrap();
    db.bulk_insert("t", random_rows(rng, 0, 700)).unwrap();
    db.execute(
        "ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7; ALTER TABLE t ADD COLUMN gap TEXT",
    )
    .unwrap();
    let late = random_rows(rng, 700, 600)
        .into_iter()
        .enumerate()
        .map(|(k, mut row)| {
            row.push(if k % 5 == 0 {
                Value::Null
            } else {
                Value::Integer(k as i64 % 3)
            });
            row.push(Value::Text(format!("g{}", k % 4)));
            row
        });
    db.bulk_insert("t", late.collect()).unwrap();
    // A whole page, single rows and rows on both sides of the ALTER.
    db.execute("DELETE FROM t WHERE id BETWEEN 128 AND 255 OR id = 3 OR id = 1000")
        .unwrap();
    db.execute("UPDATE t SET i = 5, d = 'updated' WHERE id BETWEEN 690 AND 710")
        .unwrap();
    db.execute("INSERT INTO t (id, i, r, d) VALUES (5000, 1, 0.1, 'hot'), (5001, NULL, -0.0, 'Google'), (5002, 2, NULL, NULL)")
        .unwrap();
}

const FILTERS: &[&str] = &[
    "i <> 0",
    "0 <> i",
    "i <> 1.0",
    "i < 2.5",
    "i = NULL",
    "i <> NULL",
    "i IS NULL",
    "i IS NOT NULL",
    "i IN (1, 2, -3)",
    "i NOT IN (1, 2)",
    "i IN (1, NULL)",
    "i NOT IN (1, NULL)",
    "i IN (1.0, 2)",
    "i IN (1, 'a')",
    "NOT i > 1",
    "NOT (i > 1 AND r > 5)",
    "i > 1 OR d = 'a'",
    "i <> 0 OR big > 5 OR r <> 0.0",
    "i BETWEEN 0 AND 3 AND i <> 2",
    "i NOT BETWEEN 0 AND 3",
    "i + 0 BETWEEN 0 AND 3",
    "i BETWEEN 0 AND NULL",
    "big <> 9223372036854775807",
    "big >= -9223372036854775808 AND i <> 9",
    "big * 2 > 0",
    "big = 9007199254740993.0",
    "r <> 0.0",
    "r <> 0",
    "r = -0.0 AND i <> 9",
    "r < 100 AND i <> 9",
    "r > 0.1 AND i <> 9",
    "r + 0 > 5000",
    "d <> ''",
    "'a' <> d",
    "d <> 'Google' AND d > 'A'",
    "d LIKE '%goo%'",
    "d NOT LIKE 'g%'",
    "d LIKE 'a'",
    "d LIKE '_'",
    "d LIKE '%'",
    "d LIKE '\u{e9}%'",
    "d IN ('a', 'A', '3')",
    "d IS NULL",
    "d = 3",
    "d <> 3",
    "d",
    "u LIKE '%GOOGLE?Q=1%'",
    "u NOT LIKE '%/1%'",
    "u <> 'x'",
    "u LIKE 'HTTPS://%/7/%9'",
    "u LIKE i",
    "n <> 0",
    "n IS NULL",
    "n IS NULL AND i <> 0",
    "later <> 7",
    "later IN (7, 1)",
    "gap <> 'g1'",
    "gap IS NULL",
    "id <> 5",
    "id IN (1, 700, 5001, 9999)",
    "id > 5000 AND i <> 9",
    "t.i <> t.later",
    "i = later",
    "i < later",
    "i <= later",
    "later < i",
    "i >= later",
    "n = i",
    "i < n",
    "i < r",
    "big = r",
    "r >= big",
    "big = 9007199254740992.0 + 0",
    "r = r",
    "r <= r * 2",
    "r - r = 0",
    "r - r <> i",
    "i / later > 0",
    "i + 1 <> later * 2",
    "big + 1 > i",
    "b IS NOT NULL",
    "CASE WHEN i > 0 THEN d = 'a' ELSE i END",
    "CAST(d AS INTEGER) = 3",
    "1 = 1",
    "1 = 0",
    "id < 0 AND i <> 1",
    "TIME_BUCKET(4, i) = 0",
    "i / 0 IS NULL",
    "10 / i > 3",
];

const KEYS: &[&str] = &[
    "i",
    "big",
    "d",
    "u",
    "n",
    "later",
    "gap",
    "id",
    "i + 1",
    "i - 2",
    "big + 1",
    "i * 2 - 1",
    "-i",
    "i / 3",
    "id / 100",
    "d = 'a'",
    "d IS NULL",
    "1",
    "'x'",
    "CASE WHEN i > 0 THEN d ELSE '' END",
    "CASE WHEN i > 0 THEN 1 END",
    "CAST(i AS TEXT)",
    "CAST(d AS INTEGER)",
    "TIME_BUCKET(5, id)",
    "TIME_BUCKET(5, i)",
    "r",
    "b",
    "big / -1",
];

const AGGREGATES: &[&str] = &[
    "COUNT(*)",
    "COUNT(1)",
    "COUNT(i)",
    "COUNT(n)",
    "COUNT(b)",
    "COUNT(NULL)",
    "COUNT(DISTINCT i)",
    "COUNT(DISTINCT big)",
    "COUNT(DISTINCT r)",
    "COUNT(DISTINCT d)",
    "COUNT(DISTINCT u)",
    "COUNT(DISTINCT n)",
    "COUNT(DISTINCT i + later)",
    "COUNT(DISTINCT b)",
    "COUNT(DISTINCT gap)",
    "SUM(i)",
    "SUM(big)",
    "SUM(r)",
    "SUM(n)",
    "SUM(i + 1)",
    "SUM(i * later)",
    "SUM(big * 3)",
    "SUM(i / later)",
    "SUM(i / 0)",
    "SUM(big / -1)",
    "SUM(r * (1 - i))",
    "SUM(r / i)",
    "SUM(-i)",
    "SUM(CASE WHEN d = 'a' THEN 1 ELSE 0 END)",
    "SUM(CASE WHEN i > 0 THEN r END)",
    "SUM(CASE WHEN i > 0 THEN r ELSE 1 END)",
    "SUM(CASE WHEN i > 0 THEN r ELSE 0 END)",
    "SUM(CASE WHEN d LIKE '%a%' THEN 0 WHEN i > 2 THEN r * (1 - i) WHEN u IS NULL THEN NULL ELSE 0 END)",
    "AVG(CASE WHEN d = 'a' THEN r ELSE 0 END)",
    "SUM(CASE WHEN i > 2 THEN i WHEN i > 0 THEN n ELSE id END)",
    "SUM(CASE WHEN i > 2 THEN big + 1 ELSE i END)",
    "MIN(CASE WHEN d THEN CASE WHEN i > 0 THEN r WHEN r > 0 THEN -r END ELSE 0.5 END)",
    "SUM(d)",
    "SUM(1)",
    "AVG(i)",
    "AVG(big)",
    "AVG(r)",
    "AVG(i + 1)",
    "AVG(r - 1.5)",
    "MIN(i)",
    "MIN(big)",
    "MIN(r)",
    "MIN(d)",
    "MIN(u)",
    "MIN(n)",
    "MIN(b)",
    "MAX(r)",
    "MAX(u)",
    "MAX(gap)",
    "MAX(-r)",
    "MAX(CAST(i AS TEXT))",
    "MAX(i > 1)",
    "FIRST(u, id)",
    "LAST(d, i)",
    "FIRST(r, big)",
    "LAST(i + 1, id * -1)",
    "SUM(i) + COUNT(*)",
    "COUNT(*) * 2.5",
    "1.0 * SUM(i) / COUNT(i)",
    "CASE WHEN COUNT(*) > 9 THEN MIN(d) ELSE 'few' END",
    "-SUM(i)",
    "SUM(big) / -1",
];

const HAVING: &[&str] = &[
    "COUNT(*) > 2",
    "COUNT(DISTINCT i) >= 2 AND COUNT(*) < 90",
    "SUM(r) > 0",
    "MIN(i) IS NULL",
    "NOT MAX(i) > 3",
    "a0 <> 4",
    "SUM(big / -1) > 0 OR COUNT(*) > 1",
    "3 < COUNT(*)",
    "SUM(i) > 3",
    "SUM(i) <= 2.5",
    "MAX(r) >= 0",
    "MIN(r) <> 0",
    "SUM(n) <> 1",
    "MIN(d) > 1",
    "COUNT(*) = NULL",
    "1 = 0",
];

fn random_query(rng: &mut Rng) -> String {
    let keys: Vec<&str> = (0..[0, 1, 1, 2, 3][rng.below(5)])
        .map(|_| rng.pick(KEYS))
        .collect();
    let aggs: Vec<&str> = (0..1 + rng.below(4))
        .map(|_| rng.pick(AGGREGATES))
        .collect();
    let mut items: Vec<String> = keys
        .iter()
        .enumerate()
        .map(|(n, k)| format!("{k} AS k{n}"))
        .collect();
    items.extend(aggs.iter().enumerate().map(|(n, a)| format!("{a} AS a{n}")));
    if keys.first() == Some(&"i") {
        items.push("i * 10 + 1".into());
    }
    let mut sql = format!("SELECT {} FROM t", items.join(", "));
    if rng.below(3) > 0 {
        sql += &format!(" WHERE {}", rng.pick(FILTERS));
        if rng.below(3) == 0 {
            sql += &format!(" AND {}", rng.pick(FILTERS));
        }
    }
    if !keys.is_empty() {
        // By alias or by expression.
        let by: Vec<String> = keys
            .iter()
            .enumerate()
            .map(|(n, k)| {
                if rng.below(2) == 0 {
                    k.to_string()
                } else {
                    format!("k{n}")
                }
            })
            .collect();
        sql += &format!(" GROUP BY {}", by.join(", "));
    }
    if rng.below(4) == 0 {
        sql += &format!(" HAVING {}", rng.pick(HAVING));
    }
    if rng.below(2) == 0 {
        let mut order = vec![[
            "a0",
            "a0 DESC",
            "COUNT(*) DESC",
            "SUM(i) DESC",
            "COUNT(*) % 3",
        ][rng.below(4)]
        .to_string()];
        if !keys.is_empty() && rng.below(2) == 0 {
            order.push(["k0", "k0 DESC", keys[0]][rng.below(3)].to_string());
        }
        sql += &format!(" ORDER BY {}", order.join(", "));
    }
    if rng.below(2) == 0 {
        sql += &format!(" LIMIT {}", rng.below(12));
        if rng.below(2) == 0 {
            sql += &format!(" OFFSET {}", rng.below(12));
        }
    }
    sql
}

fn compare_random_queries(seed: u64, workers: usize) {
    let file = TempDb::new("random");
    let mut rng = Rng(seed);
    let mut db = file.open(64, workers);
    mixed_table(&mut db, &mut rng);
    let (mut succeeded, mut columnar) = (0, 0);
    for n in 0..700 {
        if n == 500 {
            // The rest runs inside a transaction with its own rows, deletes and updates.
            db.execute("BEGIN").unwrap();
            db.execute("DELETE FROM t WHERE i = 2; UPDATE t SET u = 'mine', r = 0.3 WHERE i = 3")
                .unwrap();
        }
        let sql = random_query(&mut rng);
        if check(&mut db, &sql) {
            succeeded += 1;
            columnar += usize::from(is_columnar(&mut db, &sql));
        }
    }
    assert!(succeeded > 400, "only {succeeded} queries succeeded");
    assert!(
        columnar > 300,
        "only {columnar} queries took the columnar path"
    );
    db.execute("ROLLBACK").unwrap();
    // Every filter and aggregate at least once.
    for filter in FILTERS {
        check(
            &mut db,
            &format!("SELECT COUNT(DISTINCT i), SUM(r), MIN(u) FROM t WHERE {filter}"),
        );
    }
    for agg in AGGREGATES {
        check(&mut db, &format!("SELECT {agg} FROM t"));
        check(
            &mut db,
            &format!("SELECT d, {agg} FROM t WHERE i <> 1 GROUP BY d"),
        );
    }
    for key in KEYS {
        check(&mut db, &format!("SELECT {key}, COUNT(*), SUM(r) FROM t GROUP BY {key}, i ORDER BY COUNT(*) DESC LIMIT 20"));
    }
}

#[test]
fn random_queries_match_the_row_path_with_one_worker() {
    compare_random_queries(1, 1);
}

#[test]
fn random_queries_match_the_row_path_in_parallel() {
    compare_random_queries(2, 4);
    compare_random_queries(3, 3);
}

#[test]
fn issue_shapes_leave_the_row_path_and_the_others_keep_it() {
    let file = TempDb::new("plans");
    let mut db = file.open(64, 4);
    mixed_table(&mut db, &mut Rng(9));
    for sql in [
        "SELECT COUNT(*) FROM t WHERE i <> 0",
        "SELECT COUNT(DISTINCT u) FROM t",
        "SELECT d, COUNT(*) FROM t GROUP BY d ORDER BY COUNT(*) DESC",
        "SELECT SUM(i + 1), SUM(i + 2) FROM t",
        "SELECT SUM(r * (1 - i)) FROM t WHERE d LIKE '%a%'",
        "SELECT 1, u, COUNT(*) FROM t GROUP BY 1, u",
        "SELECT i, id / 60 - id / 3600 * 60 AS m, COUNT(*) FROM t GROUP BY i, m",
        "SELECT r, COUNT(DISTINCT i) FROM t GROUP BY r",
        "SELECT r, 0 - r, -r, COUNT(*) FROM t GROUP BY r, 0 - r, -r",
    ] {
        assert!(is_columnar(&mut db, sql), "{sql}\n{}", plan(&mut db, sql));
        assert!(check(&mut db, sql));
    }
    for sql in [
        "SELECT u, COUNT(DISTINCT i) FROM t GROUP BY i",
        "SELECT DISTINCT COUNT(DISTINCT i) FROM t GROUP BY d",
        "SELECT COUNT(DISTINCT b) FROM t",
    ] {
        assert!(!is_columnar(&mut db, sql), "{sql}");
        assert!(check(&mut db, sql));
    }
    // The derived table of the reference has no rowid.
    assert!(!is_columnar(
        &mut db,
        "SELECT COUNT(*) FROM t WHERE rowid <> 3"
    ));
    // An index keeps the pages that it rules out unread.
    db.execute("CREATE INDEX by_u ON t(u)").unwrap();
    let sql = "SELECT COUNT(*) FROM t WHERE u IN ('mine', 'other') AND i <> 0";
    assert!(
        plan(&mut db, sql).contains("index='by_u'"),
        "{}",
        plan(&mut db, sql)
    );
    check(&mut db, sql);
}

#[test]
fn empty_tables_and_filters_without_matches() {
    let file = TempDb::new("empty");
    let mut db = file.open(64, 4);
    db.execute("CREATE TABLE t (i INTEGER, r REAL, d TEXT)")
        .unwrap();
    let queries = [
        "SELECT COUNT(*), COUNT(DISTINCT i), SUM(i + 1), AVG(r * 2), MIN(d), 5 FROM t WHERE i <> 0",
        "SELECT COUNT(DISTINCT i) FROM t HAVING COUNT(*) > 0",
        "SELECT d, COUNT(DISTINCT i) FROM t GROUP BY d",
        "SELECT 1, COUNT(*) FROM t WHERE i <> 0 GROUP BY 1",
        "SELECT COUNT(DISTINCT i) FROM t LIMIT 0",
        "SELECT COUNT(DISTINCT i) FROM t LIMIT 5 OFFSET 1",
    ];
    for sql in queries {
        assert!(check(&mut db, sql) && is_columnar(&mut db, sql), "{sql}");
    }
    db.bulk_insert(
        "t",
        vec![vec![Value::Integer(0), Value::Null, Value::Null]; 300],
    )
    .unwrap();
    for sql in queries {
        assert!(check(&mut db, sql) && is_columnar(&mut db, sql), "{sql}");
    }
    db.execute("DELETE FROM t").unwrap();
    for sql in queries {
        assert!(check(&mut db, sql), "{sql}");
    }
}

#[test]
fn averages_beyond_53_bits_add_in_scan_order() {
    let file = TempDb::new("rounding");
    let mut db = file.open(16, 4);
    db.execute("CREATE TABLE t (g INTEGER, big INTEGER, r REAL)")
        .unwrap();
    let mut rng = Rng(5);
    let values = (0..4000).map(|k| {
        let big = (rng.below(1 << 60) as i64) - (1 << 59);
        vec![
            Value::Integer(k % 3),
            Value::Integer(big),
            Value::Real(rng.below(1 << 50) as f64 / 3.0),
        ]
    });
    db.bulk_insert("t", values.collect()).unwrap();
    for sql in [
        "SELECT AVG(big), COUNT(DISTINCT g) FROM t",
        "SELECT g, AVG(big), AVG(big + 1), SUM(r * r), AVG(r) FROM t WHERE big <> 0 GROUP BY g ORDER BY COUNT(*) DESC, g",
    ] {
        assert!(is_columnar(&mut db, sql));
        check(&mut db, sql);
    }
}

#[test]
fn errors_come_from_the_row_path() {
    let file = TempDb::new("errors");
    let mut db = file.open(16, 4);
    db.execute("CREATE TABLE t (g INTEGER, big INTEGER, d TEXT)")
        .unwrap();
    let min = |k| Value::Integer(if k == 70 { i64::MIN } else { k });
    db.bulk_insert(
        "t",
        (0..100)
            .map(|k| vec![Value::Integer(k / 50), min(k), Value::Text("x".into())])
            .collect(),
    )
    .unwrap();
    for sql in [
        "SELECT SUM(big / -1) FROM t",
        "SELECT SUM(d) FROM t WHERE g <> 5",
        "SELECT COUNT(DISTINCT missing) FROM t",
        "SELECT COUNT(DISTINCT g) FROM t WHERE missing <> 1",
        "SELECT COUNT(DISTINCT g) FROM t WHERE -d = 1",
        "SELECT COUNT(DISTINCT g) FROM t ORDER BY missing",
        "SELECT COUNT(DISTINCT g) FROM t WHERE g > 0 AND big / -1 > 0",
    ] {
        assert!(!check(&mut db, sql), "{sql}");
    }
    // HAVING removes the group whose sum fails.
    assert!(check(
        &mut db,
        "SELECT g, SUM(big / -1) FROM t GROUP BY g HAVING MIN(big) >= 0"
    ));
    assert!(check(
        &mut db,
        "SELECT SUM(big / -1), COUNT(DISTINCT g) FROM t WHERE g = 0"
    ));
    // The other side removes the row that fails.
    assert!(check(
        &mut db,
        "SELECT COUNT(DISTINCT g) FROM t WHERE NULL AND big / -1 > 0"
    ));
}

#[test]
fn snapshots_keep_their_rows() {
    let file = TempDb::new("mvcc");
    let opts = DbOptions {
        page_rows: 32,
        parallel_workers: 4,
        ..Default::default()
    };
    let shared = SharedDatabase::open_with_options(&file.0, opts).unwrap();
    let mut writer = shared.connect();
    writer
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER)")
        .unwrap();
    let values: Vec<String> = (0..300).map(|k| format!("({k}, {})", k % 7)).collect();
    writer
        .execute(&format!("INSERT INTO t VALUES {}", values.join(", ")))
        .unwrap();
    let mut reader = shared.connect();
    let sql = "SELECT COUNT(DISTINCT g), SUM(id + 1), COUNT(*) FROM t WHERE g <> 6";
    let ask = |conn: &mut MvccConnection| match conn.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => format!("{rows:?}"),
        other => panic!("{other:?}"),
    };
    reader.execute("BEGIN").unwrap();
    let before = ask(&mut reader);
    writer.execute("DELETE FROM t WHERE g = 1; INSERT INTO t VALUES (900, 50); UPDATE t SET g = 60 WHERE id = 5").unwrap();
    assert_eq!(ask(&mut reader), before);
    let after = ask(&mut writer);
    assert_ne!(after, before);
    reader.execute("COMMIT").unwrap();
    assert_eq!(ask(&mut reader), after);
}

#[test]
fn memory_limit_covers_groups_and_not_rows() {
    let file = TempDb::new("memory");
    let mut db = file.open(1024, 2);
    db.execute("CREATE TABLE t (g INTEGER, u INTEGER, d TEXT)")
        .unwrap();
    let row = |k: i64| {
        vec![
            Value::Integer(k % 9),
            Value::Integer(k),
            Value::Text(format!("text {k}")),
        ]
    };
    db.bulk_insert("t", (0..60_000).map(row).collect()).unwrap();
    drop(db);
    let limited = |limit: usize| {
        let opts = DbOptions {
            page_rows: 1024,
            parallel_workers: 2,
            memory_limit: Some(limit),
            ..Default::default()
        };
        Database::open_with_options(&file.0, opts).unwrap()
    };
    let sql =
        "SELECT g, COUNT(*), SUM(u + 1) FROM t WHERE g <> 4 GROUP BY g ORDER BY COUNT(*) DESC, g";
    let mut db = limited(1 << 20);
    assert_eq!(rows(&mut db, sql).len(), 8);
    let reference = sql.replace("FROM t", "FROM (SELECT * FROM t) AS t");
    assert!(matches!(db.execute(&reference), Err(Error::MemoryLimit(_))));
    for sql in [
        "SELECT COUNT(DISTINCT u) FROM t",
        "SELECT COUNT(DISTINCT d) FROM t",
        "SELECT u, COUNT(DISTINCT g) FROM t GROUP BY u",
    ] {
        assert!(
            matches!(db.execute(sql), Err(Error::MemoryLimit(_))),
            "{sql}"
        );
    }
    drop(db);
    assert_eq!(
        rows(&mut limited(64 << 20), "SELECT COUNT(DISTINCT d) FROM t")[0][0].to_string(),
        "60000"
    );
}

/// Runs `query` and the same query on the row path, whatever path `query` takes. The query orders
/// its groups by every key. Returns the row count, or `None` if both fail.
fn check_ordered(db: &mut Database, query: &str) -> Option<usize> {
    let reference = query.replace("FROM t", "FROM (SELECT * FROM t) AS t");
    let (got, want) = (run(db, query), run(db, &reference));
    match (&got, &want) {
        (Ok(a), Ok(b)) => assert!(a.0 == b.0 && same(&a.1, &b.1), "{query}"),
        _ => assert_eq!(
            got.as_ref().err().map(String::as_str),
            want.as_ref().err().map(String::as_str),
            "{query}"
        ),
    }
    got.ok().map(|(_, rows)| rows.len())
}

#[test]
fn many_groups_with_several_keys_leave_the_typed_path() {
    for workers in [1, 4] {
        let file = TempDb::new("several");
        let mut db = file.open(512, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, few INTEGER, r REAL, d TEXT, u TEXT)")
            .unwrap();
        let reals = [0.0, -0.0, f64::NAN, f64::INFINITY, -2.5, 0.5];
        let row = |id: i64| {
            let n = (id * 7919 % 100_003) as usize;
            let null = |every: usize, v: Value| if n % every == 0 { Value::Null } else { v };
            let k = match n % 1000 {
                1 => i64::MIN,
                2 => i64::MAX,
                _ => n as i64 / 2,
            };
            vec![
                Value::Integer(id),
                null(11, Value::Integer(k)),
                null(7, Value::Integer(n as i64 % 5 - 2)),
                null(9, Value::Real(reals[n % 6])),
                null(8, Value::Text(["", "a", "A", "\u{e9}"][n % 4].into())),
                null(13, Value::Text(format!("u{}", n / 3))),
            ]
        };
        db.bulk_insert("t", (0..30_000).map(row).collect()).unwrap();
        db.execute("ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7")
            .unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 1000 AND 3000; UPDATE t SET u = 'mine', later = 1 WHERE few = 2")
            .unwrap();
        db.execute("INSERT INTO t (id, k, few, d) VALUES (90000, 1, 1, 'a'), (90001, NULL, NULL, NULL), (90002, 1, 1, 'a')")
            .unwrap();
        let keys = ["k, few", "u, k", "d, u", "few, later, u", "few, d", "later, few, d", "k, r", "r, u"];
        for step in [
            "",
            "BEGIN; DELETE FROM t WHERE few = 1; UPDATE t SET k = 5 WHERE id > 29990",
        ] {
            db.execute(step).unwrap();
            for keys in keys {
                let base = format!(
                    "SELECT {keys}, COUNT(*) AS c, SUM(few), AVG(few), MIN(d), MAX(id) FROM t"
                );
                for rest in [
                    format!("GROUP BY {keys} ORDER BY {keys}"),
                    format!("GROUP BY {keys} ORDER BY c DESC, {keys} LIMIT 10 OFFSET 2"),
                    format!("GROUP BY {keys} HAVING c > 1 ORDER BY {keys}"),
                    format!("WHERE id > 200 AND few = 0 GROUP BY {keys} ORDER BY {keys}"),
                ] {
                    let sql = format!("{base} {rest}");
                    assert!(check_ordered(&mut db, &sql).unwrap() > 0, "{sql}");
                }
                let sql = format!("{base} GROUP BY {keys} ORDER BY {keys}");
                assert!(is_columnar(&mut db, &sql), "{sql}");
            }
        }
        db.execute("ROLLBACK").unwrap();
        let sql = "SELECT k, few, LAST(d, id), COUNT(*) FROM t GROUP BY k, few ORDER BY k, few";
        assert!(check_ordered(&mut db, sql).unwrap() > 4096);
        // One key overflows, in the last pages.
        db.execute("UPDATE t SET k = -9223372036854775808 WHERE id = 29999")
            .unwrap();
        let sql = "SELECT id, k / -1, COUNT(*) FROM t GROUP BY id, k / -1 ORDER BY id, k / -1";
        assert_eq!(check_ordered(&mut db, sql), None);
        db.execute("DELETE FROM t").unwrap();
        let sql = "SELECT k, few, COUNT(*) FROM t GROUP BY k, few ORDER BY k, few";
        assert_eq!(check_ordered(&mut db, sql), Some(0));
    }
}

#[test]
fn groups_of_all_workers_merge_in_the_order_of_the_rows() {
    let file = TempDb::new("merge");
    let mut db = file.open(64, 4);
    db.execute("CREATE TABLE t (id INTEGER, k INTEGER, few INTEGER, big INTEGER, r REAL, u TEXT)").unwrap();
    let row = |id: i64| {
        let n = id * 7919 % 10_007;
        let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
        vec![
            Value::Integer(id),
            null(11, Value::Integer(n / 3)),
            null(7, Value::Integer(n % 5)),
            Value::Integer(if id == 9000 { i64::MAX - 5 } else { 1 }),
            null(9, Value::Real([0.0, -0.0, f64::NAN, 2.5][n as usize % 4])),
            null(13, Value::Text(format!("u{}", n / 2))),
        ]
    };
    db.bulk_insert("t", (0..12_000).map(row).collect()).unwrap();
    db.execute("DELETE FROM t WHERE id BETWEEN 100 AND 900; UPDATE t SET u = 'mine' WHERE few = 2 AND k > 900").unwrap();
    db.execute("INSERT INTO t VALUES (90000, 1, 1, 1, 0.5, 'late'), (90001, NULL, NULL, 1, NULL, NULL)").unwrap();
    // With buffered rows and without.
    for step in ["", "CHECKPOINT"] {
        db.execute(step).unwrap();
        for keys in ["k", "k, few", "u", "u, k", "few, u, k", "id"] {
            for rest in ["", "HAVING COUNT(*) > 1", "ORDER BY c DESC LIMIT 7", "ORDER BY most, few DESC LIMIT 30 OFFSET 40", "ORDER BY least DESC LIMIT 5000"] {
                let sql = format!(
                    "SELECT {keys}, COUNT(*) AS c, COUNT(DISTINCT few), SUM(few), MIN(r), MAX(u) AS most, MIN(k) AS least, COUNT(DISTINCT u) \
                     FROM t GROUP BY {keys} {rest}"
                );
                assert!(check(&mut db, &sql), "{sql}");
                // Without DISTINCT, the workers divide the groups.
                let sql = format!(
                    "SELECT {keys}, few + 1, COUNT(few) AS c, SUM(few), AVG(k), MIN(r), MAX(u) AS most, MIN(k) AS least, FIRST(u, id), LAST(r, id) \
                     FROM t GROUP BY {keys}, few {rest}"
                );
                assert!(check(&mut db, &sql), "{sql}");
            }
        }
    }
    // One group fails in HAVING, and it is not among the first ones.
    assert!(!check(&mut db, "SELECT id, k, COUNT(*) FROM t GROUP BY id, k HAVING SUM(big) + 6 > 0 ORDER BY id LIMIT 3"));
    for limit in ["LIMIT 0", "LIMIT 3 OFFSET 50000", "LIMIT 100 OFFSET 11000"] {
        assert!(check(&mut db, &format!("SELECT id, k, COUNT(*) FROM t GROUP BY id, k ORDER BY k DESC, id {limit}")));
        assert!(check(&mut db, &format!("SELECT id, k, COUNT(*) FROM t GROUP BY id, k {limit}")));
    }
    // The total of one group fits, and the total of the other does not.
    assert!(check(&mut db, "SELECT id, SUM(big) FROM t GROUP BY id"));
    assert!(!check(&mut db, "SELECT id / 100000, k * 0, SUM(big) FROM t WHERE k > 0 OR id = 9000 GROUP BY id / 100000, k * 0"));

    let sql = "SELECT u, k, COUNT(*), MAX(u) FROM t GROUP BY u, k ORDER BY u, k LIMIT 50";
    let want = rows(&mut db, sql);
    // Workers that are done early take pages from others. So the timing decides how many tables the
    // groups are in before the merge, and whether a limit from 1.4 to 1.8 MiB is enough. One table
    // with all groups needs 1.1 MiB.
    for kib in (64..8192).step_by(64) {
        db.set_memory_limit(Some(kib << 10));
        match db.execute(sql) {
            Ok(mut got) => {
                assert!(kib > 1024, "{kib} KiB is enough");
                let Some(QueryResult::Rows { rows, .. }) = got.pop() else { panic!() };
                assert!(same(&rows, &want), "{kib} KiB");
            }
            Err(Error::MemoryLimit(_)) => assert!(kib < 2048, "{kib} KiB is too little"),
            Err(e) => panic!("{e}"),
        }
    }
}

#[test]
fn the_typed_path_keeps_4096_groups_with_several_keys() {
    for (groups, columnar) in [(4096, false), (4097, true)] {
        let file = TempDb::new("boundary");
        let mut db = file.open(1024, 1);
        db.execute("CREATE TABLE t (a INTEGER, b INTEGER, r REAL)").unwrap();
        let row = |n: i64| vec![Value::Integer(n % groups), Value::Integer(n % groups % 3), Value::Real(n as f64 / 4.0)];
        db.bulk_insert("t", (0..20_000).map(row).collect()).unwrap();
        let sql = "SELECT a, b, COUNT(*), SUM(b), SUM(r) FROM t GROUP BY a, b ORDER BY a, b";
        assert_eq!(is_columnar(&mut db, sql), columnar, "{groups}");
        assert_eq!(check_ordered(&mut db, sql), Some(groups as usize));
    }
}

#[test]
fn many_groups_with_several_keys_respect_the_memory_limit() {
    let file = TempDb::new("several_memory");
    let mut db = file.open(1024, 2);
    db.execute("CREATE TABLE t (a INTEGER, b INTEGER)").unwrap();
    let row = |n: i64| vec![Value::Integer(n), Value::Integer(n % 3)];
    db.bulk_insert("t", (0..60_000).map(row).collect()).unwrap();
    drop(db);
    let ask = |limit: usize| {
        let opts = DbOptions {
            page_rows: 1024,
            parallel_workers: 2,
            memory_limit: Some(limit),
            ..Default::default()
        };
        let mut db = Database::open_with_options(&file.0, opts).unwrap();
        db.execute("SELECT a, b, COUNT(*) FROM t GROUP BY a, b ORDER BY a DESC LIMIT 1")
    };
    assert!(matches!(ask(1 << 20), Err(Error::MemoryLimit(_))));
    assert!(ask(64 << 20).is_ok());
}

/// LIKE as its definition reads: '%' is any text, '_' any character, and ASCII case is ignored.
fn like(text: &[char], pattern: &[char]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some(('%', rest)) => (0..=text.len()).any(|skip| like(&text[skip..], rest)),
        Some((p, rest)) => {
            text.first()
                .is_some_and(|t| *p == '_' || t.eq_ignore_ascii_case(p))
                && like(&text[1..], rest)
        }
    }
}

#[test]
fn like_matches_its_definition() {
    let file = TempDb::new("like");
    let mut db = file.open(64, 1);
    db.execute("CREATE TABLE one (x INTEGER); INSERT INTO one VALUES (1)")
        .unwrap();
    let mut rng = Rng(4);
    // '@' and '`', and '[' and '{', differ by the bit that separates upper and lower case. The
    // letters outside ASCII share their first UTF-8 byte.
    let letters = [
        'a', 'A', 'b', '@', '`', '[', '{', '\u{e9}', '\u{c9}', '\u{e8}',
    ];
    let word = |rng: &mut Rng, wild: &[char], max: usize| -> String {
        (0..rng.below(max + 1))
            .map(|_| {
                if rng.below(3) == 0 {
                    wild[rng.below(wild.len())]
                } else {
                    {
                        let few = 4 + rng.below(7);
                        letters[rng.below(few)]
                    }
                }
            })
            .collect()
    };
    let mut matches = 0;
    for n in 0..20_000 {
        let text = word(&mut rng, &['a', 'b'], 9);
        let pattern = word(&mut rng, if n % 4 == 0 { &['%', '_'] } else { &['%'] }, 6);
        let chars = |s: &str| s.chars().collect::<Vec<_>>();
        let want = like(&chars(&text), &chars(&pattern));
        let got = rows(
            &mut db,
            &format!("SELECT '{text}' LIKE '{pattern}' FROM one"),
        );
        assert!(
            got[0][0].exact_eq(&Value::Integer(want as i64)),
            "'{text}' LIKE '{pattern}' is not {want}"
        );
        matches += want as usize;
    }
    assert!(matches > 1000, "only {matches} patterns matched");
}

/// `SUM(big + n)` reads one sum and one count per column. Overflows must stay errors, and rows that
/// the WHERE clause removes must not cause any.
#[test]
fn sums_of_a_column_and_a_constant_match_the_row_path() {
    let queries = |limit: i64| {
        [
            "SELECT SUM(big + 1), SUM(big - 1), SUM(2 + big), SUM(1 - big), SUM(big) FROM t".to_string(),
            "SELECT SUM(big + 1) + COUNT(DISTINCT g), 2 * SUM(big - 3) AS twice, SUM(big + g), SUM(g + 0.5) FROM t".to_string(),
            "SELECT SUM(big + 5), SUM(g - 5), SUM(big * 2) FROM t WHERE g = 1".to_string(),
            "SELECT SUM(big + 5), SUM(g - 5) FROM t WHERE g > 90".to_string(),
            "SELECT SUM(big + 1), COUNT(*) FROM t HAVING SUM(big + 1) > 5 ORDER BY SUM(big - 1)".to_string(),
            "SELECT g, SUM(big + 1), SUM(big - 1) FROM t GROUP BY g ORDER BY g".to_string(),
            "SELECT AVG(big + 1), MIN(big + 1), SUM(none + 1), SUM(r + 1), SUM(r - 1) FROM t".to_string(),
            format!("SELECT SUM(g + {limit}) FROM t"),
            format!("SELECT SUM(g - {limit}) FROM t"),
            format!("SELECT SUM(g + {}) FROM t", limit / 150),
            format!("SELECT SUM(g + {limit}) FROM t WHERE id = 3"),
        ]
    };
    for workers in [1, 4] {
        let file = TempDb::new(&format!("sums{workers}"));
        let mut db = file.open(16, workers);
        db.execute("CREATE TABLE t (id INTEGER, g INTEGER, big INTEGER, none INTEGER, r REAL)").unwrap();
        let mut failed = 0;
        let mut step = |db: &mut Database, sql: &str| {
            db.execute(sql).unwrap();
            for query in queries(i64::MAX - 1) {
                failed += !check(db, &query) as usize;
            }
        };
        step(&mut db, "CHECKPOINT");
        let values: Vec<String> = (0..100)
            .map(|k| format!("({k}, {}, {}, NULL, {k}.25)", k % 3, if k % 7 == 0 { "NULL".into() } else { (k * 31).to_string() }))
            .collect();
        step(&mut db, &format!("INSERT INTO t VALUES {}", values.join(", ")));
        step(&mut db, "CHECKPOINT");
        step(&mut db, "DELETE FROM t WHERE id BETWEEN 20 AND 40");
        step(&mut db, "INSERT INTO t VALUES (200, 1, 7, NULL, NULL)");
        // The sum of `big` fits, and with a constant for each row it does not.
        step(&mut db, &format!("BEGIN; UPDATE t SET big = {} WHERE id = 3", i64::MAX - 200_000));
        step(&mut db, "ROLLBACK");
        step(&mut db, &format!("UPDATE t SET big = {} WHERE id = 3", i64::MAX));
        step(&mut db, "CHECKPOINT");
        step(&mut db, &format!("UPDATE t SET big = {} WHERE id = 4", i64::MIN));
        step(&mut db, "UPDATE t SET big = NULL");
        step(&mut db, "ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7");
        assert!(check(&mut db, "SELECT SUM(later + 1), SUM(later - 1) FROM t"));
        step(&mut db, "DELETE FROM t");
        // All rows are in the buffer.
        step(&mut db, "INSERT INTO t (id, g, big, r) VALUES (1, 1, 1, 0.1), (2, 2, NULL, 0.2), (3, 3, 3, 0.3)");
        assert!(failed > 20, "{failed}");
    }
}

/// The typed path picks the groups of the result before it builds their values.
#[test]
fn one_key_picks_its_groups_like_the_row_path() {
    for workers in [1, 4] {
        let file = TempDb::new(&format!("pick{workers}"));
        let mut db = file.open(512, workers);
        db.execute("CREATE TABLE t (id INTEGER, k INTEGER, d TEXT, u TEXT, v INTEGER, big INTEGER, few TEXT, r REAL)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                null(50, Value::Integer(n % 900 - 450)),
                null(60, Value::Text(format!("d{}", n % 7))),
                null(70, Value::Text(format!("text {}", n % 1300))),
                null(4, Value::Integer(n % 13 - 6)),
                Value::Integer(if n % 900 == 77 { i64::MAX / 2 } else { 1 }),
                Value::Text(format!("f{}", n % 3)),
                null(80, Value::Real([-0.0, 0.0, 0.5][n as usize % 3] * (n % 40) as f64)),
            ]
        };
        let check_all = |db: &mut Database, filled: bool| {
            for key in ["k", "d", "u", "r"] {
                for having in ["", "HAVING c > 3", "HAVING COUNT(*) <= 2", "HAVING s <> 0", "HAVING s >= 1000000", "HAVING {k} < 'd3'", "HAVING {k} > 17", "HAVING c = NULL"] {
                    for order in ["ORDER BY {k}", "ORDER BY {k} DESC LIMIT 7", "ORDER BY s DESC, {k} LIMIT 5 OFFSET 3", "ORDER BY m, c DESC, {k}", "ORDER BY few, {k} LIMIT 9 OFFSET 100000", "ORDER BY {k} LIMIT 0"] {
                        let sql = format!("SELECT COUNT(*) AS c, {{k}}, SUM(v) AS s, MIN(few) AS few, MAX(v) AS m, AVG(r), {{k}} AS again FROM t GROUP BY {{k}} {having} {order}").replace("{k}", key);
                        assert!(!filled || plan(db, &sql).contains("VECTORIZED COLUMNAR SCAN"), "{sql}");
                        check_ordered(db, &sql);
                    }
                }
            }
        };
        check_all(&mut db, false);
        db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 1000 AND 1100; UPDATE t SET v = 40 WHERE id < 30").unwrap();
        check_all(&mut db, true);
        // Twelve rows of one group add up to more than fits. HAVING decides on the row path.
        for sql in [
            "SELECT k, SUM(big) FROM t GROUP BY k ORDER BY k LIMIT 3",
            "SELECT k, SUM(big) FROM t GROUP BY k HAVING k < 0 ORDER BY k",
            "SELECT u, SUM(big) FROM t GROUP BY u ORDER BY u",
            "SELECT few, SUM(big) FROM t GROUP BY few ORDER BY few",
        ] {
            check_ordered(&mut db, sql);
        }
        assert!(run(&mut db, "SELECT k, SUM(big) FROM t GROUP BY k ORDER BY k LIMIT 3").is_err());
        assert_eq!(rows(&mut db, "SELECT k, SUM(big) FROM t WHERE big = 1 GROUP BY k").len(), 882);
    }
}

/// Sums of reals keep the typed path, whose digits depend on the pages of each worker.
#[test]
fn many_groups_of_one_integer_key_leave_the_typed_path() {
    for workers in [1, 4] {
        let file = TempDb::new(&format!("one_integer{workers}"));
        let mut db = file.open(2048, workers);
        // `sorted` repeats in neighboring rows, `mixed` does not. `few` has few values.
        db.execute("CREATE TABLE t (id INTEGER, sorted INTEGER, mixed INTEGER, few INTEGER, r REAL, d TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 40_009;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            let mixed = match n % 5000 {
                1 => i64::MIN,
                2 => i64::MAX,
                _ => n / 2,
            };
            vec![
                Value::Integer(id),
                null(31, Value::Integer(id / 2 - 9000)),
                null(37, Value::Integer(mixed)),
                null(7, Value::Integer(n % 5)),
                // These add up without rounding, in any order.
                Value::Real(n as f64 / 8.0),
                Value::Text(format!("d{}", n % 3)),
            ]
        };
        db.bulk_insert("t", (0..40_000).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 100 AND 900; UPDATE t SET mixed = 77 WHERE id > 39900").unwrap();
        db.execute("INSERT INTO t VALUES (90000, 1, 1, 1, 0.5, 'late'), (90001, NULL, NULL, 1, NULL, NULL), (90002, 1000000, 1000000, 1, 1.0, 'a')")
            .unwrap();
        // Integers add up exactly below 2^53. Above that, the digits depend on the order as well.
        for (column, columnar) in [("few", true), ("mixed", false)] {
            let sql = format!("SELECT sorted, AVG({column}) FROM t GROUP BY sorted");
            assert_eq!(is_columnar(&mut db, &sql), columnar, "{sql}");
        }
        for (key, many) in [("sorted", true), ("mixed", true), ("few", false)] {
            for (sum, columnar) in [("SUM(few)", many), ("SUM(r)", false)] {
                let base = format!("SELECT {key}, COUNT(*) AS c, {sum}, MIN(d), MAX(id) FROM t");
                for rest in ["", "ORDER BY c DESC, {k} LIMIT 9", "WHERE id > 20000 {g} ORDER BY {k}", "WHERE few = 1 {g} ORDER BY {k} DESC", "{g} HAVING c > 1 ORDER BY {k}"] {
                    let group = format!("GROUP BY {key}");
                    let rest = if rest.contains("{g}") { rest.to_string() } else { format!("{{g}} {rest}") };
                    let rest = if rest.contains("ORDER BY") { rest } else { rest + " ORDER BY {k}" };
                    let sql = format!("{base} {rest}").replace("{g}", &group).replace("{k}", key);
                    assert!(check_ordered(&mut db, &sql).unwrap() > 0, "{sql}");
                }
                let sql = format!("{base} GROUP BY {key} ORDER BY {key}");
                assert_eq!(is_columnar(&mut db, &sql), columnar, "{sql}");
            }
        }
    }
}

#[test]
fn many_different_texts_merge_in_the_order_of_the_rows() {
    for workers in [1, 4] {
        let file = TempDb::new(&format!("texts{workers}"));
        let mut db = file.open(512, workers);
        // `u` hardly repeats in a page, but it does between pages. `few` has a dictionary.
        db.execute("CREATE TABLE t (id INTEGER, u TEXT, few TEXT, k INTEGER, r REAL)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            let text = match n % 700 {
                0 => String::new(),
                1 => "\u{e9}t\u{e9}".into(),
                _ => format!("{:x}/text {}", n * n, n / 2),
            };
            let real = Value::Real([0.0, -0.0, f64::NAN, 1.5][n as usize % 4] + (n % 300) as f64);
            vec![Value::Integer(id), null(90, Value::Text(text)), Value::Text(format!("f{}", n % 5)), null(8, Value::Integer(n % 6)), real]
        };
        db.bulk_insert("t", (0..12_000).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 100 AND 900; UPDATE t SET u = 'mine' WHERE id > 11900").unwrap();
        db.execute("INSERT INTO t VALUES (90000, 'late', 'late', 1, 0.5), (90001, NULL, NULL, 1, NULL), (90002, 'mine', 'f1', 1, 1.0)").unwrap();
        for sql in [
            "SELECT u, COUNT(*) AS c, SUM(k), MAX(few) FROM t GROUP BY u ORDER BY u",
            "SELECT u, COUNT(*) AS c, MIN(id) FROM t GROUP BY u ORDER BY c DESC, u LIMIT 9",
            "SELECT u, COUNT(*) AS c FROM t WHERE u <> 'mine' GROUP BY u ORDER BY c DESC, u LIMIT 9",
            "SELECT few, COUNT(*) AS c FROM t GROUP BY few ORDER BY few",
            "SELECT COUNT(DISTINCT u), COUNT(DISTINCT id), COUNT(DISTINCT few), SUM(k) FROM t",
            "SELECT COUNT(DISTINCT r), COUNT(DISTINCT u) FROM t WHERE k > 2",
            "SELECT k, COUNT(DISTINCT u), COUNT(DISTINCT id), COUNT(*) FROM t GROUP BY k ORDER BY k",
            "SELECT u, k, COUNT(DISTINCT few), COUNT(DISTINCT u) FROM t GROUP BY u, k ORDER BY u, k",
            "SELECT r, u, COUNT(*) FROM t GROUP BY r, u ORDER BY u, r LIMIT 3000",
        ] {
            assert!(check_ordered(&mut db, sql).unwrap() > 0, "{sql}");
        }
        // Without ORDER BY, the groups come in the order of their first rows.
        assert!(check(&mut db, "SELECT u, COUNT(DISTINCT id), MIN(few) FROM t GROUP BY u"));
        for (key, columnar) in [("u", true), ("few", false)] {
            let sql = format!("SELECT {key}, COUNT(*) FROM t GROUP BY {key}");
            assert_eq!(is_columnar(&mut db, &sql), columnar && workers > 1, "{sql}");
        }
    }
}

#[test]
fn few_groups_with_several_keys_use_the_pair_maps_if_nothing_rounds() {
    for workers in [1, 4] {
        let file = TempDb::new(&format!("few{workers}"));
        let mut db = file.open(512, workers);
        db.execute("CREATE TABLE t (id INTEGER, a INTEGER, b INTEGER, r REAL, d TEXT, e TEXT, u TEXT)").unwrap();
        let queries = [
            ("a, b", "COUNT(*), COUNT(r), SUM(b), MIN(a), MAX(u)", true),
            ("a - 1, a, b * 2", "COUNT(*)", true),
            ("d, a", "COUNT(*), SUM(a)", true),
            ("d, e", "COUNT(*), SUM(a)", false),
            ("a, b", "SUM(r)", false),
            ("a, b", "AVG(a)", true),
            ("a, b", "AVG(r)", false),
            ("a, b", "MIN(r)", false),
            ("a, r", "COUNT(*)", true),
            ("TIME_BUCKET(5, a), b", "COUNT(*)", false),
        ];
        let check_all = |db: &mut Database, any: bool, pages: bool| {
            for (keys, aggs, columnar) in queries {
                for filter in ["", "WHERE id > 300 AND b >= 1 "] {
                    let sql = format!("SELECT {keys}, {aggs} FROM t {filter}GROUP BY {keys} ORDER BY {keys}");
                    assert_eq!(check_ordered(db, &sql).unwrap() > 0, any, "{sql}");
                    // Only pages have dictionaries.
                    let columnar = columnar || keys == "d, e" && !pages;
                    assert!(!any || is_columnar(db, &sql) == columnar, "{sql}");
                }
            }
        };
        check_all(&mut db, false, false);
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let text = |every: i64, v: String| if n % every == 0 { Value::Null } else { Value::Text(v) };
            let int = |every: i64, v: i64| if n % every == 0 { Value::Null } else { Value::Integer(v) };
            let real = Value::Real((n % 9) as f64 / 4.0);
            vec![Value::Integer(id), int(11, n % 40), int(7, n % 3), real, text(5, format!("d{}", n % 4)), text(9, format!("e{}", n % 6)), text(8, format!("u{n}"))]
        };
        // All rows in the buffer first, then pages, then both.
        for id in 0..400 {
            let values: Vec<String> = row(id).iter().map(|v| match v {
                Value::Text(text) => format!("'{text}'"),
                Value::Null => "NULL".into(),
                Value::Integer(v) => v.to_string(),
                Value::Real(v) => format!("{v:?}"),
                Value::Blob(_) => unreachable!(),
            }).collect();
            db.execute(&format!("INSERT INTO t VALUES ({})", values.join(", "))).unwrap();
        }
        check_all(&mut db, true, false);
        db.bulk_insert("t", (400..6000).map(row).collect()).unwrap();
        check_all(&mut db, true, true);
        db.execute("DELETE FROM t WHERE id BETWEEN 1000 AND 1700; UPDATE t SET a = 77 WHERE id = 5000").unwrap();
        check_all(&mut db, true, true);
    }
}

#[test]
fn a_sum_with_zeros_keeps_its_type() {
    let file = TempDb::new("zeros");
    let mut db = file.open(64, 4);
    db.execute("CREATE TABLE t (g INTEGER, i INTEGER, r REAL)").unwrap();
    // Group 0 has reals, group 1 only zeros, group 2 only NULL, and group 3 only the real -0.0.
    let row = |n: i64| {
        let g = n % 4;
        let real = if g == 3 { -0.0 } else { 0.1 * n as f64 };
        vec![Value::Integer(g), Value::Integer([n % 2, 0, 5, 1][g as usize]), Value::Real(real)]
    };
    db.bulk_insert("t", (0..400).map(row).collect()).unwrap();
    db.execute("INSERT INTO t VALUES (4, 1, NULL), (4, 9, 7.5)").unwrap();
    let sum = "SUM(CASE WHEN i = 1 THEN r WHEN i = 5 THEN NULL ELSE 0 END)";
    let sql = format!("SELECT g, {sum} FROM t GROUP BY g ORDER BY g");
    assert!(is_columnar(&mut db, &sql) && check(&mut db, &sql));
    let got = rows(&mut db, &sql);
    assert!(matches!(
        [&got[0][1], &got[1][1], &got[2][1], &got[3][1], &got[4][1]],
        [Value::Integer(0), Value::Integer(0), Value::Null, Value::Real(_), Value::Integer(0)]
    ), "{got:?}");
    for sql in [
        format!("SELECT {sum}, AVG(CASE WHEN i = 1 THEN r ELSE 0 END), 100.0 * {sum} / SUM(r) FROM t"),
        format!("SELECT {sum} FROM t WHERE g = 1"),
        format!("SELECT {sum} FROM t WHERE g = 9"),
        format!("SELECT g, COUNT(*) FROM t GROUP BY g HAVING {sum} = 0 ORDER BY {sum}, g"),
    ] {
        assert!(is_columnar(&mut db, &sql) && check(&mut db, &sql), "{sql}");
    }
    // Another integer keeps the row path.
    let sql = "SELECT SUM(CASE WHEN i = 1 THEN r ELSE 1 END) FROM t";
    assert!(!is_columnar(&mut db, sql) && check(&mut db, sql));
}

/// Keys that add a number to another key split no group, but their overflow is still an error.
#[test]
fn shifted_keys_group_like_the_row_path() {
    let (min, max) = (i64::MIN, i64::MAX);
    for workers in [1, 4] {
        let file = TempDb::new(&format!("shifted{workers}"));
        let mut db = file.open(64, workers);
        db.execute("CREATE TABLE t (id INTEGER, k INTEGER, r REAL, d TEXT)").unwrap();
        let row = |id: i64| {
            let k = if id % 9 == 0 { Value::Null } else { Value::Integer(id * 7919 % 300 - 150) };
            vec![Value::Integer(id), k, Value::Real([-0.0, 0.0, 0.5][id as usize % 3]), Value::Text(format!("{}", id % 4))]
        };
        db.bulk_insert("t", (0..3000).map(row).collect()).unwrap();
        let queries = [
            "SELECT k, k - 1, k - 2, k + 3, COUNT(*) AS c FROM t GROUP BY k, k - 1, k - 2, k + 3 ORDER BY c DESC, k LIMIT 10",
            "SELECT k - 1, COUNT(*) FROM t GROUP BY k - 1, k ORDER BY k - 1 DESC LIMIT 7 OFFSET 2",
            "SELECT k + 1 AS a, d, t.k AS b, SUM(id) FROM t WHERE id > 40 GROUP BY a, d, b HAVING k + 1 > 5 ORDER BY a, d",
            "SELECT COUNT(*) FROM t GROUP BY k, k + 1",
            "SELECT k + 1, d, COUNT(*) FROM t GROUP BY k + 1, d",
            "SELECT k, COUNT(*) FROM t GROUP BY k, k + 1 HAVING k + 1",
            "SELECT k + 1 + 1, (k + 1) * 2, COUNT(*) + 1, SUM(id) - 1, AVG(id) + 1, MIN(d) FROM t GROUP BY k, k + 1 ORDER BY COUNT(*) + 1, k",
            "SELECT r, r + 1, d, COUNT(*) FROM t GROUP BY r, r + 1, d",
        ];
        for sql in queries {
            assert!(check(&mut db, sql) && is_columnar(&mut db, sql), "{sql}");
        }
        db.execute(&format!("INSERT INTO t VALUES (5000, {max}, 1.0, 'x'), (5001, {min}, 1.0, 'x')")).unwrap();
        for sql in queries {
            check(&mut db, sql);
        }
        for (sql, works) in [
            ("SELECT k, COUNT(*) FROM t GROUP BY k, k + 1", false),
            ("SELECT k, COUNT(*) FROM t GROUP BY k, k - 1", false),
            ("SELECT k, COUNT(*) FROM t GROUP BY k, k + 1 HAVING k < 9 LIMIT 1", false),
            ("SELECT k, k + 0, COUNT(*) FROM t GROUP BY k, k + 0 ORDER BY k", true),
            ("SELECT k, k + 1, COUNT(*) FROM t WHERE id <> 5000 GROUP BY k, k + 1 ORDER BY k", true),
            ("SELECT k, k - 1, COUNT(*) FROM t WHERE k > -900 GROUP BY k, k - 1 ORDER BY k DESC", true),
            ("SELECT k, COUNT(*) FROM t GROUP BY k, k - 9223372036854775807", false),
            ("SELECT k, COUNT(*) FROM t WHERE id < 0 GROUP BY k, k + 1", true),
        ] {
            assert_eq!(check(&mut db, sql), works, "{sql}");
        }
        // Over a join, the two tables have a column of the same name.
        db.execute("DELETE FROM t WHERE id >= 5000; CREATE TABLE s (id INTEGER PRIMARY KEY, k INTEGER)").unwrap();
        db.execute("INSERT INTO s SELECT id, id - id / 5 * 5 FROM t WHERE id < 200").unwrap();
        for sql in [
            "SELECT s.k, s.k + 1, t.k - 1, COUNT(*) AS c FROM t JOIN s ON s.id = t.id GROUP BY s.k, s.k + 1, t.k, t.k - 1 ORDER BY c DESC, s.k, t.k LIMIT 50",
            "SELECT t.k, s.k + 1, COUNT(*) AS c FROM t JOIN s ON s.id = t.id GROUP BY t.k, s.k + 1 ORDER BY c DESC, t.k, s.k + 1",
        ] {
            assert!(check(&mut db, sql), "{sql}");
        }
    }
}

/// A CASE whose values are text columns and literals reads its dictionaries, not one row at a time.
#[test]
fn text_cases_match_the_row_path() {
    for workers in [1, 4] {
        let file = TempDb::new("text_case");
        let mut db = file.open(256, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, few TEXT, many TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                null(11, Value::Integer(n % 4)),
                null(7, Value::Text(["", "a", "\u{e9}"][n as usize % 3].into())),
                null(13, Value::Text(format!("text {n}"))),
            ]
        };
        db.bulk_insert("t", (0..5000).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 300 AND 700; INSERT INTO t VALUES (9000, 1, 'a', 'late'), (9001, NULL, NULL, NULL)").unwrap();
        for case in [
            "CASE WHEN k = 0 THEN few ELSE '' END",
            "CASE WHEN k = 0 THEN many WHEN k > 1 THEN few END",
            "CASE WHEN few = 'a' THEN many WHEN many LIKE '%7' THEN NULL WHEN k IS NULL THEN 'a' ELSE few END",
            "CASE WHEN k = 9 THEN 'none' ELSE many END",
            "CASE WHEN k = 9 THEN few END",
            "CASE WHEN k = 1 THEN 'x' ELSE CASE WHEN k = 2 THEN few ELSE many END END",
        ] {
            for sql in [
                format!("SELECT {case} AS c, COUNT(*) FROM t GROUP BY {case} ORDER BY c"),
                format!("SELECT k, {case} AS c, COUNT(*) FROM t WHERE id > 100 AND k <> 3 GROUP BY k, c ORDER BY k, c"),
                format!("SELECT k, COUNT({case}), COUNT(DISTINCT {case}), MIN({case}), MAX({case}) FROM t GROUP BY k ORDER BY k"),
            ] {
                assert!(check(&mut db, &sql), "{sql}");
                assert!(is_columnar(&mut db, &sql), "{sql}");
            }
        }
        // The first row that fails gives the error.
        assert!(!check(&mut db, "SELECT CASE WHEN id + 9223372036854775807 > 0 THEN few ELSE many END, COUNT(*) FROM t GROUP BY 1"));
    }
}

/// The first workers find no row, or only NULLs in a key. Their maps do not know the type of the key.
#[test]
fn workers_without_values_of_a_key_keep_the_order() {
    let file = TempDb::new("empty_parts");
    let mut db = file.open(256, 4);
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT, r REAL, i INTEGER, few TEXT)").unwrap();
    let row = |id: i64| {
        let n = id * 7919 % 10_007;
        let late = |v: Value| if id < 3000 { Value::Null } else { v };
        vec![
            Value::Integer(id),
            late(Value::Text(format!("t{n}"))),
            late(Value::Real((n - 5000) as f64 / 4.0)),
            late(Value::Integer(n - 5000)),
            Value::Text(["b", "a", ""][n as usize % 3].into()),
        ]
    };
    db.bulk_insert("t", (0..8000).map(row).collect()).unwrap();
    let keys = ["s", "r", "i", "CASE WHEN i < 0 THEN s ELSE few END", "few, s", "r, few", "s, r", "id, s", "r, s, i"];
    // Zone maps skip no page. The last two leave no rows, and only rows of the last worker.
    for filter in ["id >= 0", "id + 0 > 2500", "id + 0 > 4000", "id + 0 < 3500", "id + 0 < 0", "id + 0 > 7900"] {
        for key in keys {
            for order in ["ASC", "DESC"] {
                for limit in ["", " LIMIT 7", " LIMIT 5 OFFSET 40"] {
                    let by = key.split(", ").map(|k| format!("{k} {order}")).collect::<Vec<_>>().join(", ");
                    let sql = format!("SELECT {key}, COUNT(*), SUM(i), MIN(s), MAX(r) FROM t WHERE {filter} GROUP BY {key} ORDER BY {by}{limit}");
                    assert!(check_ordered(&mut db, &sql).is_some(), "{sql}");
                }
            }
        }
        for sql in ["SELECT COUNT(DISTINCT s), COUNT(DISTINCT r) FROM t", "SELECT few, COUNT(DISTINCT s), COUNT(DISTINCT r) FROM t"] {
            let group = if sql.contains("few") { " GROUP BY few ORDER BY few" } else { "" };
            assert!(check_ordered(&mut db, &format!("{sql} WHERE {filter}{group}")).is_some());
        }
    }
}

/// A table of one page takes the branch for one worker, which reads through the cache.
#[test]
fn small_tables_show_every_change() {
    let file = TempDb::new("small_cached");
    let mut db = file.open(1000, 4);
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, v INTEGER)").unwrap();
    db.bulk_insert("t", (0..900).map(|id| vec![Value::Integer(id), Value::Integer(id % 7), Value::Integer(id)]).collect()).unwrap();
    for change in [
        "DELETE FROM t WHERE id < 0",
        "UPDATE t SET v = v + 1000 WHERE id < 100",
        "VACUUM",
        "DELETE FROM t WHERE g = 3",
        "VACUUM",
        "BEGIN; UPDATE t SET v = 0; ROLLBACK",
        "DROP TABLE t; CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, v INTEGER); INSERT INTO t VALUES (1, 2, 3)",
        "VACUUM",
    ] {
        db.execute(change).unwrap();
        for sql in [
            "SELECT COUNT(*), SUM(v), MAX(v) FROM t",
            "SELECT SUM(v), COUNT(*) FROM t WHERE v BETWEEN 50 AND 1050",
            "SELECT g, COUNT(*), SUM(v) FROM t GROUP BY g ORDER BY g",
            "SELECT g + 1, COUNT(DISTINCT v) FROM t GROUP BY g + 1 ORDER BY 1",
        ] {
            let want = rows(&mut db, &sql.replace("FROM t", "FROM (SELECT * FROM t) AS t"));
            for _ in 0..2 {
                assert!(same(&rows(&mut db, sql), &want), "after {change}: {sql}");
            }
        }
    }
}


/// Global aggregates of plain columns with simple filters stay on the typed path, which `check`
/// does not compare. The REAL values are halves, so every order of adding gives the same sum.
#[test]
fn filters_without_group_by_match_the_row_path() {
    let numbers = "COUNT(*), COUNT(v), MIN(v), MAX(v), MIN(r), MAX(r), AVG(h), SUM(h), MIN(big), MAX(big), AVG(v), SUM(v), MIN(s), MAX(s)";
    for workers in [1, 4] {
        let file = TempDb::new("typed_filter");
        let mut db = file.open(200, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, ts INTEGER, v INTEGER, big INTEGER, r REAL, h REAL, s TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                Value::Integer(id * 3),
                null(7, Value::Integer(n % 100 - 50)),
                Value::Integer([i64::MIN, i64::MIN + 1, n, i64::MAX - 1, i64::MAX][n as usize % 5]),
                null(5, Value::Real([1.5, f64::NAN, n as f64, f64::INFINITY, -2.5][n as usize % 5])),
                null(9, Value::Real(n as f64 / 2.0)),
                null(8, Value::Text(format!("t{}", n % 30))),
            ]
        };
        db.bulk_insert("t", (0..3000).map(row).collect()).unwrap();
        let mut filters: Vec<String> = [
            "ts BETWEEN 600 AND 4000",
            "ts >= 191 AND ts <= 192",
            "ts > 192 AND ts < 384",
            "ts > 4000 AND ts < 600",
            "ts = 1200",
            "ts BETWEEN 0 AND 9000 AND v > 0",
            "v >= -10 AND v < 10",
            "v BETWEEN -50 AND 49",
            "r > 100.0",
            "r <= 1.5",
            "ts > 300 AND r >= 0.0",
            "s >= 't2' AND ts < 5000",
        ]
        .map(String::from)
        .to_vec();
        for edge in [i64::MIN + 1, i64::MAX - 1, i64::MAX] {
            filters.extend(["<", "<=", "=", ">=", ">"].map(|op| format!("big {op} {edge}")));
        }
        filters.push("big > 9223372036854775806 AND big <= 9223372036854775807".into());
        let compare = |db: &mut Database| {
            for filter in &filters {
                let sql = format!("SELECT {numbers} FROM t WHERE {filter}");
                assert!(plan(db, &sql).contains("VECTORIZED COLUMNAR SCAN"), "{sql}");
                let want = rows(db, &sql.replace("FROM t", "FROM (SELECT * FROM t) AS t"));
                // Twice, because the second run finds the pages in the cache.
                for _ in 0..2 {
                    let got = rows(db, &sql);
                    assert!(same(&got, &want), "{workers} workers, {sql}\n  got {got:?}\n want {want:?}");
                }
            }
        };
        compare(&mut db);
        db.execute("DELETE FROM t WHERE id IN (0, 63, 64, 65, 199, 200, 400, 1333, 2999) OR id BETWEEN 500 AND 710").unwrap();
        compare(&mut db);
        db.execute("UPDATE t SET v = 77, h = 0.5 WHERE id BETWEEN 300 AND 900; INSERT INTO t VALUES (9000, 1200, 5, 7, 0.5, 1.5, 'z')").unwrap();
        compare(&mut db);
    }
}

/// The values of all types come in runs and also far apart, on pages with and without a dictionary.
#[test]
fn distinct_values_of_all_workers_count_once() {
    for workers in [1, 4] {
        let file = TempDb::new("distinct");
        let mut db = file.open(256, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, i INTEGER, r REAL, few TEXT, many TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                Value::Integer(id / 40 % 9),
                null(11, Value::Integer(if id % 3 == 0 { id / 5 } else { n * 1_000_003 })),
                null(9, Value::Real([0.0, -0.0, f64::NAN, n as f64 / 4.0][n as usize % 4])),
                null(5, Value::Text(["", "a", "\u{e9}", "b"][(id / 7) as usize % 4].into())),
                null(13, Value::Text(format!("text {}", n % 3000))),
            ]
        };
        db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
        let compare = |db: &mut Database| {
            for filter in ["", " WHERE id + 0 > 3000", " WHERE id + 0 < 2000", " WHERE i > 0 AND few <> 'a'", " WHERE id + 0 < 0"] {
                for sql in [
                    "SELECT COUNT(DISTINCT i) FROM t",
                    "SELECT COUNT(DISTINCT few), COUNT(few) FROM t",
                    "SELECT COUNT(DISTINCT many), COUNT(DISTINCT r), SUM(i), MIN(many) FROM t",
                    "SELECT COUNT(DISTINCT few), COUNT(DISTINCT g), COUNT(DISTINCT i + g) FROM t",
                ] {
                    assert!(check_ordered(db, &format!("{sql}{filter}")).is_some());
                }
                for key in ["g", "few", "few, g", "r", "i, few", "id"] {
                    let sql = format!("SELECT {key}, COUNT(DISTINCT many), COUNT(DISTINCT i), COUNT(DISTINCT r), MAX(id), COUNT(DISTINCT few) FROM t{filter} GROUP BY {key} ORDER BY {key}");
                    assert!(check_ordered(db, &sql).is_some());
                }
            }
        };
        compare(&mut db);
        // Rows that no page has yet repeat old values and bring new ones.
        db.execute("DELETE FROM t WHERE id BETWEEN 500 AND 900; INSERT INTO t VALUES (9000, 1, 77, 0.0, 'new', 'text 1'), (9001, 1, 77, 2.5, 'a', 'late'), (9002, 99, NULL, NULL, NULL, NULL)").unwrap();
        compare(&mut db);
    }
}

/// A NULL has the code of some text, which must still count if all its rows come later.
#[test]
fn a_null_does_not_hide_a_distinct_text() {
    for texts in [["", "a"], ["a", ""], ["b", "a"], ["a", "b"]] {
        let file = TempDb::new("distinct_null");
        let mut db = file.open(256, 1);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT)").unwrap();
        let text = |id: i64| if id < 50 { Value::Null } else { Value::Text(texts[(id >= 150) as usize].into()) };
        db.bulk_insert("t", (0..256).map(|id| vec![Value::Integer(id), text(id)]).collect()).unwrap();
        assert_eq!(rows(&mut db, "SELECT COUNT(DISTINCT s) FROM t")[0][0].to_string(), "2", "{texts:?}");
    }
}

/// Computed keys come from the chosen rows alone. They include NULL, and the texts and FIRST and LAST
/// take the other code of the typed path.
#[test]
fn filtered_buckets_match_the_row_path() {
    for workers in [1, 4] {
        let file = TempDb::new("buckets");
        let mut db = file.open(256, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, ts INTEGER, v INTEGER, big INTEGER, h REAL, s TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                null(13, Value::Integer(id * 7 - 20_000 + n % 90)),
                null(7, Value::Integer(n % 100 - 50)),
                Value::Integer(if n % 50 == 1 { i64::MAX } else { n }),
                null(9, Value::Real(n as f64 / 2.0)),
                null(8, Value::Text(format!("t{}", n % 30))),
            ]
        };
        db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
        let keys = ["TIME_BUCKET(60, ts)", "TIME_BUCKET(7, ts)", "TIME_BUCKET(100000, ts)", "ts / 60", "ts - 5", "ts * 3"];
        let aggregates = ["COUNT(*), COUNT(v), SUM(v), AVG(v)", "SUM(h), AVG(h), MIN(h), MAX(v), MIN(s)", "FIRST(v, id), LAST(h, id), COUNT(*)"];
        let filters = ["v > 0", "id < 1", "ts BETWEEN -300 AND 9000 AND v <= 20", "s >= 't2'", "v < -100"];
        let compare = |db: &mut Database| {
            for key in keys {
                for list in aggregates {
                    for filter in filters {
                        let sql = format!("SELECT {key} AS k, {list} FROM t WHERE {filter} GROUP BY {key} ORDER BY k");
                        check_ordered(db, &sql);
                    }
                }
            }
        };
        compare(&mut db);
        assert!(plan(&mut db, "SELECT TIME_BUCKET(60, ts), COUNT(*) FROM t WHERE v > 0 GROUP BY TIME_BUCKET(60, ts)").contains("VECTORIZED COLUMNAR SCAN"));
        // The key overflows in rows that the filter leaves out, and then in chosen ones.
        let sql = "SELECT big + 1 AS k, COUNT(*) FROM t WHERE big < 10007 GROUP BY big + 1 ORDER BY k";
        check_ordered(&mut db, sql);
        assert!(run(&mut db, &sql.replace("big < 10007", "big > 0")).is_err());
        db.execute("DELETE FROM t WHERE id IN (0, 255, 256, 5999) OR id BETWEEN 700 AND 1100").unwrap();
        db.execute("UPDATE t SET v = 77, ts = NULL WHERE id BETWEEN 3000 AND 3010; INSERT INTO t VALUES (9000, 1200, 5, 7, 0.5, 'z')").unwrap();
        compare(&mut db);
    }
}

/// Two and three texts with few values each. The dictionaries differ between the pages, and a filter
/// leaves some pages too few rows for a table of all combinations.
#[test]
fn combinations_of_dictionaries_group_like_the_row_path() {
    for workers in [1, 4] {
        let file = TempDb::new("combinations");
        let mut db = file.open(512, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a TEXT, b TEXT, c TEXT, v INTEGER, h REAL)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let page = id / 512;
            // Pages 5 and 6 have no NULL.
            let text = |null: i64, name: &str, k: i64| if n % null == 0 && !(5..7).contains(&page) { Value::Null } else { Value::Text(format!("{name}{k}")) };
            vec![
                Value::Integer(id),
                text(11, "a", n % 3 + page % 2),
                text(7, "b", n / 3 % 2),
                text(if page == 3 { 1 } else { 13 }, "", n / 6 % 2),
                Value::Integer(n % 100),
                Value::Real(n as f64 / 2.0),
            ]
        };
        db.bulk_insert("t", (0..5000).map(row).collect()).unwrap();
        let queries = |db: &mut Database| {
            for keys in ["a, b", "b, a", "c, b, a", "a, c", "a, v"] {
                for filter in ["", "WHERE v < 60", "WHERE v = 5", "WHERE b = 'b1'", "WHERE a IS NULL", "WHERE id > 4990"] {
                    let sql = format!("SELECT {keys}, COUNT(*), SUM(v * 2), SUM(h), MIN(id), COUNT(DISTINCT v) FROM t {filter} GROUP BY {keys}");
                    assert!(is_columnar(db, &sql), "{sql}");
                    assert!(check(db, &sql), "{sql}");
                }
            }
        };
        queries(&mut db);
        db.execute("DELETE FROM t WHERE id BETWEEN 600 AND 900 OR id IN (0, 511, 512)").unwrap();
        db.execute("INSERT INTO t VALUES (9000, 'new', 'b1', NULL, 5, 0.5), (9001, NULL, NULL, '0', 5, 0.5)").unwrap();
        queries(&mut db);
    }
}

/// Conditions joined with AND, on the typed path and on the one in `src/aggregate.rs`. Some pages
/// have no NULL, and some pass all rows, none or every second one.
#[test]
fn joined_conditions_keep_the_rows_of_the_row_path() {
    for workers in [1, 4] {
        let file = TempDb::new("conditions");
        let mut db = file.open(300, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, r REAL, s TEXT, u TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let or_null = |null: i64, v: Value| if n % null == 0 && id / 300 % 3 != 1 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                or_null(11, Value::Integer(if id < 900 { id / 64 % 2 * 50 } else { n % 100 })),
                or_null(7, Value::Integer(n / 100)),
                or_null(5, Value::Real(if n % 17 == 0 { f64::NAN } else { (n % 40) as f64 / 4.0 })),
                or_null(13, Value::Text(format!("s{}", n % 4))),
                or_null(3, Value::Text(format!("text {n}"))),
            ]
        };
        db.bulk_insert("t", (0..4000).map(row).collect()).unwrap();
        db.execute("DELETE FROM t WHERE id BETWEEN 600 AND 700 OR id IN (0, 299, 300, 3999)").unwrap();
        db.execute("INSERT INTO t VALUES (9000, 50, 51, 2.5, 's1', 'text 5'), (9001, NULL, 1, NULL, NULL, NULL)").unwrap();

        // The first ones can take the typed path.
        let typed = ["a = 50", "a > 49", "a >= 50", "a < 50", "b <= 50", "a BETWEEN 20 AND 60", "r > 2.5", "r >= 2.5", "r < 2.5", "r <= 2.5",
            "s = 's1'", "s >= 's2'", "s <= 's1'", "u = 'text 5'", "u >= 'text 5'", "u <= 'text 5'", "s = 'none'", "id > 3000"];
        let others = ["a < b", "a <= b", "a > b", "a >= b", "a = b", "a <> b", "50 > a", "50 = a", "a <> 50", "a NOT BETWEEN 20 AND 60", "b BETWEEN a AND 60",
            "b BETWEEN 20 AND a", "s <> 's1'", "s IN ('s1', 's3')", "s NOT IN ('s1', 's3')", "s NOT IN ('s1', NULL)", "s IN ('s1', 2)", "u IN ('text 5', 'text 7')",
            "u NOT IN ('text 5')", "s LIKE '%1'", "s NOT LIKE '%1'", "u LIKE '%5%'", "a IN (0, 50)", "a IS NULL", "a + 1 < b", "a < r", "(a = 50 OR s = 's2')", "1 < 2", "2 < 1", "a > NULL"];
        let all: Vec<&str> = typed.iter().chain(&others).copied().collect();
        let mut rng = Rng(7919);
        let mut paths = [0, 0];
        for i in 0..600 {
            let count = 1 + i % 4;
            let from = if i % 2 == 0 { &typed[..] } else { &all[..] };
            let filter = (0..count).map(|_| rng.pick(from)).collect::<Vec<_>>().join(" AND ");
            let sql = format!("SELECT COUNT(*), SUM(id), MIN(id), MAX(id) FROM t WHERE {filter}");
            paths[is_columnar(&mut db, &sql) as usize] += 1;
            let want = rows(&mut db, &sql.replace("FROM t", "FROM (SELECT * FROM t) AS t"));
            let found = rows(&mut db, &sql);
            assert!(same(&found, &want), "{sql}\n{found:?}\n{want:?}");
        }
        assert!(paths[0] > 100 && paths[1] > 100, "{paths:?}");

        // A condition hides the error of another one in either order, if it removes the row.
        let sum = |filter: &str| format!("SELECT COUNT(*), SUM(id + 1) FROM t WHERE {filter}");
        let fails = "(a - b) * 4611686018427387904 * 4 < 5";
        assert!(check(&mut db, &sum(&format!("a = b AND {fails}"))));
        assert!(check(&mut db, &sum(&format!("a >= b AND a <= b AND {fails} AND b > 3"))));
        assert!(check(&mut db, &sum(&format!("{fails} AND a = b"))));
        assert!(check(&mut db, &sum(&format!("b <> 3 AND {fails} AND a = b"))));
        assert!(!check(&mut db, &sum(&format!("a <= b AND {fails}"))));
    }
}

/// Integer keys in small and large ranges, up to the ends of the type, on the typed path. The values
/// are halves, so no sum rounds.
#[test]
fn integer_keys_of_any_range_group_like_the_row_path() {
    for workers in [1, 4] {
        let file = TempDb::new("ranges");
        let mut db = file.open(400, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, few INTEGER, gap INTEGER, low INTEGER, high INTEGER, ends INTEGER, v INTEGER, h REAL, n INTEGER)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            // The range of `gap` is just below and just above a quarter of a page.
            let gap = if id % 400 == 0 { 98 + id / 400 % 4 } else { n % 90 };
            let or_null = |null: bool, v: Value| if null { Value::Null } else { v };
            vec![
                Value::Integer(id),
                or_null(id / 400 == 3 && n % 5 == 0, Value::Integer(n % 5 * (n % 3) - 4)),
                // The first key of a page is not the one of the page before.
                Value::Integer(gap + id / 400 * 10),
                Value::Integer(i64::MIN + n % 7),
                Value::Integer(i64::MAX - n % 7),
                Value::Integer([i64::MIN, 0, i64::MAX][n as usize % 3]),
                Value::Integer(n - 5000),
                or_null(id / 400 == 5 && n % 4 == 0, Value::Real(n as f64 / 2.0)),
                or_null(n % 6 == 0, Value::Integer(n)),
            ]
        };
        db.bulk_insert("t", (0..6003).map(row).collect()).unwrap();
        let compare = |db: &mut Database| {
            for key in ["few", "gap", "low", "high", "ends", "id"] {
                for filter in ["", "WHERE v > 0", "WHERE v = 17", "WHERE id >= 5990", "WHERE v > 90000"] {
                    let sql = format!("SELECT {key}, COUNT(*), COUNT(n), COUNT(h), SUM(v), AVG(h), AVG(v), SUM(h), MIN(v) FROM t {filter} GROUP BY {key} ORDER BY {key}");
                    assert!(plan(db, &sql).contains("VECTORIZED COLUMNAR SCAN"), "{sql}");
                    let want = rows(db, &sql.replace("FROM t", "FROM (SELECT * FROM t) AS t"));
                    assert!(same(&rows(db, &sql), &want), "{sql}");
                }
            }
        };
        compare(&mut db);
        db.execute("DELETE FROM t WHERE id BETWEEN 700 AND 1300 OR id IN (0, 399, 400)").unwrap();
        db.execute("INSERT INTO t VALUES (9000, 77, 3, 0, 0, 5, 17, 0.5, 1), (9001, NULL, 3, 0, 0, 5, 17, NULL, NULL)").unwrap();
        compare(&mut db);
    }
}

#[test]
fn a_limit_picks_the_groups_of_the_row_path_among_ties() {
    for workers in [1, 4] {
        let file = TempDb::new("ties");
        let mut db = file.open(200, workers);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER, r REAL, u TEXT)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 30_011;
            let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
            vec![
                Value::Integer(id),
                // Nearly every group has one row. The first groups in the table are the last in order.
                null(5003, Value::Integer(match n { 1 => i64::MIN, 2 => i64::MAX, _ => 3000 - id + id % 3 })),
                null(7, Value::Integer(n % 9 - 4)),
                null(11, Value::Real([0.0, -0.0, f64::NAN, -2.5][n as usize % 4])),
                null(13, Value::Text(format!("u{}", n / 2))),
            ]
        };
        db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
        let change = "DELETE FROM t WHERE id BETWEEN 50 AND 1150 OR b = 2; INSERT INTO t VALUES (90000, 3000, 1, 0.5, 'late'), (90001, NULL, NULL, NULL, NULL), (90002, 3000, 1, 0.5, 'late')";
        for step in ["", change] {
            db.execute(step).unwrap();
            for order in [
                "c DESC, a, b", "c DESC, a DESC, b DESC", "c, b, a", "c DESC", "c", "b DESC, a", "a, b", "b + 1, a", "b - 1 DESC, a DESC",
                "s, a DESC", "r DESC, a", "b, r, c DESC", "c + 1 DESC, a DESC", "m DESC, a", "a * 0, a",
            ] {
                for (having, limit) in [
                    ("", "LIMIT 1"), ("", "LIMIT 10"), ("", "LIMIT 40 OFFSET 33"), ("", "LIMIT 700 OFFSET 100"),
                    ("HAVING s > 0", "LIMIT 10"), ("HAVING b * 2 > 0", "LIMIT 10"),
                ] {
                    let sql = format!("SELECT a, b, r, COUNT(*) AS c, SUM(b) AS s, MAX(u) AS m FROM t GROUP BY a, b, r {having} ORDER BY {order} {limit}");
                    assert!(check(&mut db, &sql), "{sql}");
                }
            }
            assert!(is_columnar(&mut db, "SELECT a, b, r, COUNT(*) AS c FROM t GROUP BY a, b, r ORDER BY c DESC, a LIMIT 10"));
        }
    }
}

/// The workers share the last row of the limit, and which one they see depends on their timing.
#[test]
fn a_limit_gives_one_result_whatever_the_workers_do_first() {
    let file = TempDb::new("timing");
    let queries: Vec<String> = ["c", "c DESC, few DESC, u", "s, few", "few + 1, u"]
        .iter()
        .flat_map(|order| {
            ["LIMIT 1", "LIMIT 10 OFFSET 95", "LIMIT 300 OFFSET 1000"].map(|limit| {
                format!("SELECT k, few, u, COUNT(*) AS c, SUM(few) AS s FROM t GROUP BY k, few, u ORDER BY {order} {limit}")
            })
        })
        .collect();
    let mut want = Vec::new();
    for workers in [1, 2, 4, 8] {
        let mut db = file.open(100, workers);
        if workers == 1 {
            db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, few INTEGER, u TEXT)").unwrap();
            // Few different sort keys, so nearly every cut is between groups that tie.
            let row = |id: i64| {
                let n = id * 7919 % 10_007;
                let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
                vec![
                    Value::Integer(id),
                    null(503, Value::Integer(n / 2)),
                    null(5, Value::Integer(n % 3)),
                    null(7, Value::Text(format!("u{}", n % 4))),
                ]
            };
            db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
            want = queries.iter().map(|sql| {
                assert!(check(&mut db, sql), "{sql}");
                rows(&mut db, sql)
            }).collect();
        }
        for (sql, want) in queries.iter().zip(&want) {
            for _ in 0..8 {
                assert!(same(&rows(&mut db, sql), want), "{workers} workers: {sql}");
            }
        }
    }
}

/// The first pages take much longer than the others, so workers take pages of each other, at other
/// places in each run. Groups stay in the order of their first row.
#[test]
fn a_worker_that_takes_pages_of_another_changes_no_result() {
    let file = TempDb::new("uneven");
    let queries = [
        "SELECT u, COUNT(*), MIN(id), MAX(id), SUM(n), COUNT(DISTINCT k) FROM t GROUP BY u",
        "SELECT k, u, COUNT(*), AVG(n) FROM t GROUP BY k, u",
        "SELECT k, COUNT(DISTINCT u), COUNT(DISTINCT n), SUM(n) FROM t GROUP BY k",
        "SELECT k + 1, r, COUNT(*), MAX(u) FROM t WHERE id > 150 GROUP BY k + 1, r",
        "SELECT COUNT(DISTINCT u), COUNT(*), SUM(n), MIN(u) FROM t",
        "SELECT k, SUM(r), AVG(r), COUNT(DISTINCT u) FROM t GROUP BY k",
        // Fails on the last pages only.
        "SELECT k, u, SUM(big + 1) FROM t GROUP BY k, u",
        "SELECT k + 1, SUM(big * 2) FROM t GROUP BY k + 1",
    ];
    let mut want: Vec<String> = Vec::new();
    for workers in [1, 2, 4, 8] {
        let mut db = file.open(50, workers);
        if workers == 1 {
            db.execute("CREATE TABLE t (id INTEGER, k INTEGER, n INTEGER, r REAL, u TEXT, big INTEGER)").unwrap();
            let row = |id: i64| {
                let n = id * 7919 % 10_007;
                let text = if id < 1000 { format!("{n} {}", "long text ".repeat(300)) } else { format!("u{}", n % 60) };
                let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
                vec![
                    Value::Integer(id),
                    null(11, Value::Integer(n % 90)),
                    null(7, Value::Integer(n - 5000)),
                    null(5, Value::Real([0.0, -0.0, f64::NAN, 0.1][n as usize % 4])),
                    null(13, Value::Text(text)),
                    Value::Integer(if id == 5900 { i64::MAX } else { 1 }),
                ]
            };
            db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
            db.execute("DELETE FROM t WHERE id BETWEEN 2000 AND 2120; INSERT INTO t VALUES (9000, 3, 1, 0.5, 'hot', 1)").unwrap();
        }
        for (i, sql) in queries.iter().enumerate() {
            // EXPLAIN runs the query, so it fails for the last two.
            assert!(i > 5 || is_columnar(&mut db, sql), "{sql}");
            for _ in 0..10 {
                let got = format!("{:?}", run(&mut db, sql));
                if want.len() == i {
                    let reference = sql.replace("FROM t", "FROM (SELECT * FROM t) AS t");
                    assert_eq!(got, format!("{:?}", run(&mut db, &reference)), "{sql}");
                    want.push(got.clone());
                }
                assert!(got == want[i], "{workers} workers: {sql}");
            }
        }
    }
    assert!(want[6].starts_with("Err") && want[7].starts_with("Err"), "{want:?}");
}

/// Sums of whole REAL numbers are exact in any order, so workers add them up on their own. One other
/// number changes that, and the zone maps do not show it if it lies between two whole ones.
#[test]
fn sums_of_whole_reals_keep_every_digit() {
    let big = (1u64 << 53) as f64;
    // A value for some rows, and which rows. The page of row 4,100 also has larger and smaller values.
    let cases: [(&str, Option<f64>, fn(i64) -> bool); 10] = [
        ("whole", None, |_| false),
        ("fraction", Some(2.1), |id| id == 4100),
        ("many fractions", Some(0.1), |id| id > 4100),
        ("fractions between whole numbers", Some(0.1), |id| id % 3 == 0),
        ("negative zero", Some(-0.0), |id| id % 3 == 0),
        ("nan", Some(f64::NAN), |id| id == 4100),
        ("infinity", Some(f64::INFINITY), |id| id == 4100),
        ("beyond 53 bits", Some(big), |id| id % 1000 == 7),
        ("beyond an integer", Some(1e300), |id| id % 1000 == 7),
        ("deleted fraction", Some(0.1), |id| (2000..2100).contains(&id)),
    ];
    let queries = [
        // The typed path does not take this filter.
        "SELECT k, few, SUM(r), AVG(r), COUNT(r), MIN(r), MAX(r) FROM t WHERE id + n >= 0 GROUP BY k, few",
        "SELECT few + 1, SUM(r), COUNT(DISTINCT k), AVG(n) FROM t GROUP BY few + 1",
        "SELECT few + 1, SUM(r), AVG(s), COUNT(DISTINCT k) FROM t WHERE id <> 4100 GROUP BY few + 1",
        "SELECT few, k, SUM(r + 1), SUM(s) FROM t GROUP BY few, k",
        // s has no NULL in the pages.
        "SELECT few + 1, SUM(s), COUNT(DISTINCT k) FROM t GROUP BY few + 1",
        "SELECT SUM(r), AVG(r), COUNT(DISTINCT few) FROM t",
    ];
    for (name, value, at) in cases {
        let file = TempDb::new("whole");
        let mut want: Vec<String> = Vec::new();
        for workers in [1, 2, 8] {
            let mut db = file.open(50, workers);
            if workers == 1 {
                db.execute("CREATE TABLE t (id INTEGER, k INTEGER, few INTEGER, n INTEGER, r REAL, s REAL)").unwrap();
                let row = |id: i64| {
                    let n = id * 7919 % 10_007;
                    let null = |every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
                    let r = value.filter(|_| at(id)).unwrap_or((n % 101 - 50) as f64);
                    let few = if n % 97 == 0 { 100 + id } else { n % 5 };
                    vec![
                        Value::Integer(id),
                        null(11, Value::Integer(n % 9000)),
                        Value::Integer(few),
                        Value::Integer(n),
                        if at(id) { Value::Real(r) } else { null(7, Value::Real(r)) },
                        Value::Real(value.filter(|_| at(id)).unwrap_or((n % 7) as f64)),
                    ]
                };
                db.bulk_insert("t", (0..6000).map(row).collect()).unwrap();
                db.execute("DELETE FROM t WHERE id BETWEEN 2000 AND 2100").unwrap();
            }
            for (i, sql) in queries.iter().enumerate() {
                for _ in 0..2 {
                    let got = format!("{:?}", rows(&mut db, sql));
                    if want.len() == i {
                        let reference = sql.replace("FROM t", "FROM (SELECT * FROM t) AS t");
                        assert_eq!(got, format!("{:?}", rows(&mut db, &reference)), "{name}: {sql}");
                        want.push(got.clone());
                    }
                    assert!(got == want[i], "{name}, {workers} workers: {sql}");
                }
                // EXPLAIN reads the pages too, so it comes last.
                assert!(is_columnar(&mut db, sql), "{sql}");
            }
            // Buffered rows of one group, all whole and then with fractions.
            for v in [4.0, 0.1] {
                let buffered: String = (9001..9030).map(|id| format!(", ({id}, 1, 2, 3, {v:?}, {v:?})")).collect();
                db.execute(&format!("BEGIN; INSERT INTO t VALUES (9000, 1, 2, 3, NULL, NULL){buffered}")).unwrap();
                for sql in queries {
                    assert!(check(&mut db, sql), "{name}: {sql}");
                }
                db.execute("ROLLBACK").unwrap();
            }
        }
    }
}

/// The pages before the first fraction are added up on their own and the others in order. The first
/// query after opening finds the fraction while it reads, the next ones see it in the cached page.
#[test]
fn a_fraction_in_any_page_keeps_every_digit() {
    let queries = [
        "SELECT k, SUM(r), AVG(r), COUNT(r), MIN(id) FROM t WHERE id + few >= 0 GROUP BY k",
        "SELECT few + 1, SUM(r), AVG(r), COUNT(DISTINCT k) FROM t GROUP BY few + 1",
        "SELECT SUM(r), AVG(r), COUNT(DISTINCT few) FROM t",
    ];
    // 60 pages of 100 rows. From the first number to the second, every third row has a
    // fraction, and one table has NULLs. The zone maps show only whole numbers.
    let last = 5999;
    for (from, to) in [(3, 3), (150, 150), (799, 799), (850, 850), (2999, 2999), (3000, 3000), (5950, 5950), (700, last), (4500, last)] {
        let file = TempDb::new("any_page");
        let mut db = file.open(100, 1);
        db.execute("CREATE TABLE t (id INTEGER, k INTEGER, few INTEGER, r REAL)").unwrap();
        let row = |id: i64| {
            let n = id * 7919 % 10_007;
            let r = if (from..=to).contains(&id) && (from == to || id % 3 == 0) { 0.1 } else { (n % 101 - 50) as f64 };
            let r = if from == 700 && n % 7 == 0 { Value::Null } else { Value::Real(r) };
            vec![Value::Integer(id), Value::Integer(n % 2500), Value::Integer(n % 5), r]
        };
        db.bulk_insert("t", (0..=last).map(row).collect()).unwrap();
        db.execute("BEGIN; INSERT INTO t VALUES (6000, 1, 2, 7.0), (6001, 9000, 2, 7.0); COMMIT").unwrap();
        let ask = |db: &mut Database, sql: &str| format!("{:?}", rows(db, sql));
        let want = queries.map(|sql| ask(&mut db, &sql.replace("FROM t", "FROM (SELECT * FROM t) AS t")));
        drop(db);
        for workers in [2, 8] {
            for (sql, want) in queries.iter().zip(&want) {
                let mut db = file.open(100, workers);
                for read in ["first", "second"] {
                    assert!(ask(&mut db, sql) == *want, "{from}, {workers} workers, {read} read: {sql}");
                }
                // EXPLAIN reads the pages too, so it comes last.
                assert!(is_columnar(&mut db, sql), "{sql}");
            }
        }
    }
}

/// The sums of the pages before a fraction take memory while the others are added up in order.
#[test]
fn a_fraction_needs_no_more_memory_than_one_worker_in_order() {
    // The first row has a fraction in one table, so all its pages are added up in order.
    let smallest = |sql: &str, fraction: i64| {
        let file = TempDb::new("fraction_memory");
        let mut db = file.open(500, 8);
        db.execute("CREATE TABLE t (id INTEGER, k INTEGER, w INTEGER, r REAL)").unwrap();
        let row = |id: i64| {
            let r = if id == fraction { 0.5 } else { (id % 9) as f64 };
            vec![Value::Integer(id), Value::Integer(id / 2), Value::Integer(id % 2000), Value::Real(r)]
        };
        db.bulk_insert("t", (0..30_000).map(row).collect()).unwrap();
        let want = rows(&mut db, sql);
        let (mut low, mut high) = (0, 64 << 20);
        while high - low > 4 << 10 {
            let limit = (low + high) / 2;
            db.execute(&format!("SET memory_limit = {limit}")).unwrap();
            match run(&mut db, sql) {
                Ok(got) => {
                    assert!(same(&got.1, &want));
                    high = limit;
                }
                Err(err) if err.contains("memory_limit") => low = limit,
                Err(err) => panic!("{err}"),
            }
        }
        high
    };
    for sql in [
        "SELECT k, SUM(r) FROM t WHERE id + k >= 0 GROUP BY k",
        // All workers have the same groups.
        "SELECT w, SUM(r) FROM t WHERE id + k >= 0 GROUP BY w",
    ] {
        let in_order = smallest(sql, 1);
        for fraction in [-1, 15_000, 29_990] {
            let got = smallest(sql, fraction);
            assert!(got <= in_order + (32 << 10), "{fraction}: {got} bytes, in order {in_order}: {sql}");
        }
    }
}
