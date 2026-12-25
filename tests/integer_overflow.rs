//! Integer `+`, `-`, `*`, `/`, unary minus and `SUM` fail with `integer overflow` instead of
//! returning a wrapped number, whichever path runs the query.
//!
//! `FROM (SELECT * FROM t) AS t` always takes the row path, so it is the reference for the others.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

const MAX: i64 = i64::MAX;
const MIN: i64 = i64::MIN;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDb(PathBuf);

impl TempDb {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let file = format!("squishdb_overflow_{}_{}.sqdb", std::process::id(), n);
        TempDb(std::env::temp_dir().join(file))
    }

    fn open(&self, page_rows: usize, workers: usize) -> Database {
        let opts = DbOptions { page_rows, parallel_workers: workers, ..Default::default() };
        Database::open_with_options(&self.0, opts).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", self.0.display(), suffix));
        }
    }
}

type Rows = Vec<Vec<Value>>;

fn run(db: &mut Database, sql: &str) -> Result<Rows, String> {
    match db.execute(sql).map_err(|e| e.to_string())?.pop() {
        Some(QueryResult::Rows { rows, .. }) => Ok(rows),
        _ => Ok(Vec::new()),
    }
}

fn rows(db: &mut Database, sql: &str) -> Rows {
    run(db, sql).unwrap_or_else(|e| panic!("{sql}\n{e}"))
}

fn ints(rows: &Rows) -> Vec<Vec<i64>> {
    let int = |v: &Value| match v {
        Value::Integer(i) => *i,
        other => panic!("expected an integer, got {other:?}"),
    };
    rows.iter().map(|r| r.iter().map(int).collect()).collect()
}

#[track_caller]
fn fails(db: &mut Database, sql: &str) {
    match run(db, sql) {
        Err(e) if e.to_lowercase().contains("integer overflow") => {}
        other => panic!("{sql}\nexpected an integer overflow, got {other:?}"),
    }
}

/// Runs a query that reads `FROM t` as it is and on the row path. Rows come back sorted.
#[track_caller]
fn both(db: &mut Database, sql: &str) -> Result<Rows, String> {
    assert_eq!(sql.matches("FROM t").count(), 1, "{sql}");
    let sorted = |rows: Result<Rows, String>| {
        rows.map(|mut rows| {
            rows.sort_by_key(|r| format!("{r:?}"));
            rows
        })
    };
    let fast = sorted(run(db, sql));
    let slow = sorted(run(db, &sql.replace("FROM t", "FROM (SELECT * FROM t) AS t")));
    assert_eq!(format!("{fast:?}"), format!("{slow:?}"), "{sql}");
    fast
}

fn literal(v: Option<i64>) -> String {
    v.map_or("NULL".into(), |v| v.to_string())
}

/// `t(id, g, s, k)` with one row per value, where g and s name the group.
fn load(db: &mut Database, values: &[(Option<i64>, Option<i64>)]) {
    run(db, "CREATE TABLE t (id INTEGER PRIMARY KEY, g INTEGER, s TEXT, k INTEGER)").unwrap();
    let row = |(id, (g, k)): (usize, &(Option<i64>, Option<i64>))| {
        let s = g.map_or("NULL".into(), |g| format!("'g{g}'"));
        format!("({id}, {}, {s}, {})", literal(*g), literal(*k))
    };
    let all: Vec<String> = values.iter().enumerate().map(row).collect();
    for part in all.chunks(500) {
        run(db, &format!("INSERT INTO t VALUES {}", part.join(", "))).unwrap();
    }
}

#[test]
fn operators_at_the_limits() {
    let file = TempDb::new();
    let mut db = file.open(64, 1);
    run(&mut db, "CREATE TABLE t (hi INTEGER, lo INTEGER, one INTEGER, n INTEGER, r REAL)").unwrap();
    run(&mut db, &format!("INSERT INTO t VALUES ({MAX}, {MIN}, 1, NULL, 1.0)")).unwrap();
    for flushed in [false, true] {
        if flushed {
            db.checkpoint().unwrap();
        }
        for (expr, want) in [
            ("hi + 0", MAX),
            ("lo + hi", -1),
            ("lo - 0", MIN),
            ("hi - hi", 0),
            ("-hi", MIN + 1),
            ("-(-hi)", MAX),
            ("lo * one", MIN),
            ("hi * -1", MIN + 1),
            ("3037000499 * 3037000499", 9223372030926249001),
            ("lo / one", MIN),
            ("lo + one - one", MIN),
        ] {
            assert_eq!(ints(&both(&mut db, &format!("SELECT {expr} FROM t")).unwrap()), [[want]], "{expr}");
            assert_eq!(ints(&both(&mut db, &format!("SELECT SUM({expr}) FROM t")).unwrap()), [[want]], "{expr}");
        }
        for expr in [
            "hi + one", "one + hi", "lo - one", "lo + -1", "hi - -1", "0 - lo", "-lo", "lo * -1",
            "hi * 2", "2 * lo", "3037000500 * 3037000500", "lo / -1", "hi + one - one",
        ] {
            for sql in [
                format!("SELECT {expr} FROM t"),
                format!("SELECT SUM({expr}) FROM t"),
                format!("SELECT AVG({expr}) FROM t"),
                format!("SELECT COUNT({expr}) FROM t"),
                format!("SELECT COUNT(DISTINCT {expr}) FROM t"),
                format!("SELECT MAX({expr}) FROM t"),
                format!("SELECT COUNT(*) FROM t GROUP BY {expr}"),
                format!("SELECT COUNT(*) FROM t GROUP BY {expr}, one"),
                format!("SELECT one FROM t ORDER BY {expr}"),
                format!("SELECT one FROM t WHERE {expr} <> 5"),
            ] {
                let got = both(&mut db, &sql);
                assert!(got.as_ref().is_err_and(|e| e.to_lowercase().contains("integer overflow")), "{sql}: {got:?}");
            }
        }
        // REAL arithmetic rounds, and NULL is not a number that can overflow.
        for expr in ["hi + r", "hi * 2.0", "lo - 1.0", "n + hi", "n * lo", "-n", "SUM(n)"] {
            both(&mut db, &format!("SELECT {expr} FROM t")).unwrap();
        }
    }
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Sums against exact 128-bit ones, for every kind of key, page size and worker count.
#[test]
fn sums_are_exact_or_fail() {
    let mut rng = Rng(0x5eed_1130_0000_0001);
    let (mut fitted, mut overflowed, mut left_the_range) = (0, 0, 0);
    for round in 0..60 {
        let count = [3, 40, 700][round % 3];
        let groups = 1 + rng.below(5);
        // Opposite extremes in most rounds, so partial sums leave the range and come back.
        let spread = [2, 6, 8][rng.below(3) as usize];
        let mut values: Vec<(Option<i64>, Option<i64>)> = Vec::new();
        while values.len() < count {
            let g = rng.below(groups + 1).checked_sub(1).map(|g| g as i64);
            let v = [MAX, MIN, MAX - 3, MIN + 9, 1, -1, 12345, 0][rng.below(spread) as usize];
            values.push((g, (rng.below(9) > 0).then_some(v)));
            if rng.below(8) > 0 {
                values.push((g, Some(if v == MIN { MAX } else { -v })));
            }
        }
        let start = rng.below(values.len() as u64) as usize;
        values.rotate_left(start);

        let file = TempDb::new();
        let mut db = file.open([4, 64, 4096][rng.below(3) as usize], [1, 4][rng.below(2) as usize]);
        load(&mut db, &values);
        if rng.below(4) > 0 {
            db.checkpoint().unwrap();
        }
        let gone = rng.below(5) as i64;
        run(&mut db, &format!("DELETE FROM t WHERE id >= {gone} AND id < {}", gone * 2)).unwrap();

        for skip in [None, Some(MAX), Some(MIN)] {
            let mut want: BTreeMap<Option<i64>, (i128, bool)> = BTreeMap::new();
            let mut all = (0i128, false);
            for (id, (g, k)) in values.iter().enumerate() {
                let id = id as i64;
                if (id >= gone && id < gone * 2) || (skip.is_some() && (k.is_none() || *k == skip)) {
                    continue;
                }
                let group = want.entry(*g).or_default();
                for sum in [&mut all, group] {
                    if let Some(k) = k {
                        *sum = (sum.0 + *k as i128, true);
                        left_the_range += i64::try_from(sum.0).is_err() as usize;
                    }
                }
            }
            let value = |(sum, any): (i128, bool)| match i64::try_from(sum) {
                _ if !any => Some(Value::Null),
                Ok(sum) => Some(Value::Integer(sum)),
                Err(_) => None,
            };
            let filter = match skip {
                None => String::new(),
                Some(v) if round % 2 == 0 => format!("WHERE k <> {v}"),
                Some(MAX) => format!("WHERE k < {MAX}"),
                Some(v) => format!("WHERE k > {v}"),
            };
            for arg in ["k", "k + 0"] {
                let sql = format!("SELECT SUM({arg}) FROM t {filter}");
                match (both(&mut db, &sql), value(all)) {
                    (Ok(got), Some(want)) => {
                        assert_eq!(format!("{got:?}"), format!("{:?}", [[want]]), "round {round}: {sql}");
                        fitted += 1;
                    }
                    (Err(e), None) if e.contains("integer overflow") => overflowed += 1,
                    (got, want) => panic!("round {round}: {sql}\n got {got:?}\nwant {want:?}"),
                }
                let fits = want.values().all(|&sum| value(sum).is_some());
                for keys in ["g", "s", "g, s", "g + 0", "g * 3, s"] {
                    let sql = format!("SELECT MIN(g), SUM({arg}) FROM t {filter} GROUP BY {keys}");
                    match both(&mut db, &sql) {
                        Ok(got) if fits => {
                            let mut want: Vec<String> = want
                                .iter()
                                .map(|(g, &sum)| {
                                    let g = g.map_or(Value::Null, Value::Integer);
                                    format!("{:?}", vec![g, value(sum).unwrap()])
                                })
                                .collect();
                            want.sort();
                            let got: Vec<String> = got.iter().map(|r| format!("{r:?}")).collect();
                            assert_eq!(got, want, "round {round}: {sql}");
                            fitted += 1;
                        }
                        Err(e) if !fits && e.contains("integer overflow") => overflowed += 1,
                        got => panic!("round {round}: {sql}\n got {got:?}\nwant {want:?}"),
                    }
                }
                // HAVING can remove the groups that do not fit.
                let good = want.iter().find(|(g, &sum)| g.is_some() && value(sum).is_some());
                if let Some((Some(g), &sum)) = good {
                    let sql = format!("SELECT g, SUM({arg}) FROM t {filter} GROUP BY g HAVING g = {g}");
                    let want = vec![vec![Value::Integer(*g), value(sum).unwrap()]];
                    assert_eq!(format!("{:?}", both(&mut db, &sql).unwrap()), format!("{want:?}"), "{sql}");
                }
            }
        }
    }
    assert!(fitted > 200 && overflowed > 200 && left_the_range > 1000, "{fitted} {overflowed} {left_the_range}");
}

/// Small values, with the extremes in rows that some condition removes.
fn guarded(page_rows: usize, workers: usize, rows: i64) -> (TempDb, Database) {
    let file = TempDb::new();
    let mut db = file.open(page_rows, workers);
    let value = |i: i64| match i % 50 {
        7 => (Some(9), Some(MAX)),
        8 => (Some(9), Some(MIN)),
        9 => (Some(9), None),
        _ => (Some(i % 3), Some(i % 100)),
    };
    load(&mut db, &(0..rows).map(value).collect::<Vec<_>>());
    db.checkpoint().unwrap();
    (file, db)
}

#[test]
fn removed_rows_do_not_fail() {
    for (page_rows, workers, count) in [(16, 1, 400), (16, 4, 400), (4096, 1, 400), (1024, 4, 6_000)] {
        let (_file, mut db) = guarded(page_rows, workers, count);
        for index in [false, true] {
            if index {
                run(&mut db, "CREATE INDEX t_g ON t (g)").unwrap();
            }
            let kept = "g < 9";
            for filter in [
                "g < 9",
                "k BETWEEN -1000 AND 1000",
                "g IN (0, 1, 2)",
                "s <> 'g9'",
                "g < 9 AND k * 2 >= 0",
                "k * 2 >= 0 AND g < 9",
                "k + 1 > 0 AND k - 1 < 1000 AND g < 9",
                "k * 2 >= 0 AND g = 9 AND g < 9 OR g < 9",
                "g < 9 OR k * 2 < 0 AND g < 9",
                "k BETWEEN -1000 AND 1000 AND -k <= 0",
                "NOT (g = 9 OR k * 2 < 0)",
                "CASE WHEN g = 9 THEN 0 ELSE k * 2 >= 0 END",
            ] {
                for query in [
                    "SELECT id, k + 1, k * 2, -k FROM t WHERE",
                    "SELECT SUM(k) FROM t WHERE",
                    "SELECT SUM(k * 2), AVG(k + 1), COUNT(DISTINCT k - 1) FROM t WHERE",
                    "SELECT k + 1, COUNT(*) FROM t WHERE # GROUP BY k + 1",
                    "SELECT k - 1, s, MAX(k * 3) FROM t WHERE # GROUP BY k - 1, s",
                    "SELECT -k, SUM(-k) FROM t WHERE # GROUP BY -k",
                ] {
                    let query = if query.contains('#') { query.into() } else { format!("{query} #") };
                    let got = both(&mut db, &query.replace('#', filter)).unwrap_or_else(|e| panic!("{filter}: {query}: {e}"));
                    let want = both(&mut db, &query.replace('#', kept)).unwrap();
                    assert!(!got.is_empty());
                    assert_eq!(format!("{got:?}"), format!("{want:?}"), "{filter}: {query}");
                }
            }
            // A comparison with NULL removes every row, and an OR needs both sides.
            assert_eq!(rows(&mut db, "SELECT id FROM t WHERE k * 2 > 0 AND g = NULL").len(), 0);
            for filter in ["k * 2 >= 0", "k * 2 >= 0 AND g = 9", "k * 2 >= 0 OR g < 5", "g < 5 OR k * 2 >= 0"] {
                for item in ["id", "COUNT(*)", "SUM(g)"] {
                    let got = both(&mut db, &format!("SELECT {item} FROM t WHERE {filter}"));
                    assert!(got.is_err_and(|e| e.contains("integer overflow")), "{item} {filter}");
                }
            }
        }

        // A CASE branch that is not taken.
        for sql in [
            "SELECT id, CASE WHEN g < 9 THEN k * 2 ELSE 0 END FROM t",
            "SELECT SUM(CASE WHEN g < 9 THEN k * 2 END) FROM t",
            "SELECT g, SUM(CASE WHEN g = 9 THEN 0 ELSE k + 1 END) FROM t GROUP BY g",
            "SELECT g, CASE WHEN g < 9 THEN SUM(k * 2) END FROM t GROUP BY g HAVING g < 9",
        ] {
            both(&mut db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        fails(&mut db, "SELECT id, CASE WHEN g = 9 THEN k * 2 ELSE 0 END FROM t");

        // Rows in the buffer, then deleted rows in stored pages.
        run(&mut db, &format!("INSERT INTO t VALUES (900001, 9, 'g9', {MAX}), (900002, 0, 'g0', 5)")).unwrap();
        both(&mut db, "SELECT SUM(k * 2) FROM t WHERE g < 9").unwrap();
        fails(&mut db, "SELECT SUM(k * 2) FROM t");
        run(&mut db, "DELETE FROM t WHERE g = 9").unwrap();
        for sql in ["SELECT k * 2 FROM t", "SELECT SUM(k * 2), SUM(-k) FROM t", "SELECT k + 1, COUNT(*) FROM t GROUP BY k + 1"] {
            both(&mut db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
    }
}

#[test]
fn joins_fail_only_for_rows_they_return() {
    for (page_rows, extra) in [(8, 0), (8, 300), (4096, 0)] {
        let file = TempDb::new();
        let mut db = file.open(page_rows, 1);
        run(&mut db, "CREATE TABLE a (id INTEGER, k INTEGER, f INTEGER)").unwrap();
        run(&mut db, "CREATE TABLE b (id INTEGER, m INTEGER, f INTEGER)").unwrap();
        run(&mut db, &format!("INSERT INTO a VALUES (1, 10, 0), (2, {MAX}, 1), (3, 30, 0), (4, NULL, 0), (5, {MIN}, 0)")).unwrap();
        run(&mut db, &format!("INSERT INTO b VALUES (1, 5, 0), (2, 6, 1), (3, {MAX}, 1), (4, 8, 0)")).unwrap();
        // More rows on one side change the join order.
        for i in 0..extra {
            run(&mut db, &format!("INSERT INTO {} VALUES ({}, 1, 7)", ["a", "b"][i % 2], 1000 + i)).unwrap();
        }
        db.checkpoint().unwrap();
        // Row 2 fails on k, row 3 fails on m, and row 5 has no partner.
        for sql in [
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.k * 2 > 0 AND b.f = 0 AND a.f = 0",
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.k * 2 > 0 AND b.f = 0",
            "SELECT a.id FROM b JOIN a ON a.id = b.id AND a.k * 2 > 0 WHERE b.f = 0",
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.k + b.m > 0 AND a.k < 30",
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE b.m * 3 > 0 AND a.k - 1 < 25 AND b.f = 0",
            "SELECT a.id FROM a JOIN b ON a.id = b.id AND a.k + b.m > 0 WHERE b.f = 0",
            "SELECT a.id FROM (SELECT * FROM a) AS a JOIN b ON a.id = b.id WHERE a.k * 2 > 0 AND b.f = 0",
            "SELECT a.id FROM a LEFT JOIN b ON a.id = b.id WHERE a.k * 2 > 0 AND b.f = 0",
            "SELECT a.id FROM a LEFT JOIN b ON b.m * 2 > 0 AND a.id = b.id AND b.f = 0 WHERE b.m > 0 AND a.k > 0",
            "SELECT a.id FROM a JOIN b ON a.id * 1 = b.id WHERE a.k * 2 > 0 AND b.f = 0",
        ] {
            let mut got = ints(&run(&mut db, sql).unwrap_or_else(|e| panic!("{sql}: {e}")));
            got.sort();
            assert_eq!(got, [[1]], "{sql}");
        }
        for sql in [
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.k * 2 > 0",
            "SELECT a.id FROM a JOIN b ON a.id = b.id AND a.k * 2 > 0",
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.k + b.m > 0",
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE a.k + b.m > 0 AND b.f = 1",
            "SELECT a.id FROM a LEFT JOIN b ON a.id = b.id WHERE a.k * 2 > 0",
            "SELECT a.id FROM a LEFT JOIN b ON a.id = b.id AND b.m * 2 > 0",
            "SELECT a.id FROM a JOIN b ON a.k + b.m > 0",
            "SELECT a.k + b.m FROM a JOIN b ON a.id = b.id",
            "SELECT SUM(a.k + b.m) FROM a JOIN b ON a.id = b.id",
            "SELECT SUM(a.k) FROM a JOIN b ON b.id = 1 OR b.id = 2 WHERE a.k > 0",
        ] {
            fails(&mut db, sql);
        }
        // A condition that fails must not hide a wrong name.
        for sql in [
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE nope = 1 AND a.f = 99",
            "SELECT a.id FROM a JOIN b ON a.id = b.id WHERE nope = 1 AND a.k * 2 > 0",
        ] {
            let got = run(&mut db, sql);
            assert!(got.as_ref().map_or_else(|e| e.contains("nope"), |r| r.is_empty()), "{sql}: {got:?}");
        }
    }
}

#[test]
fn windows() {
    let file = TempDb::new();
    let mut db = file.open(64, 1);
    load(&mut db, &[(Some(0), Some(MAX)), (Some(0), Some(-5)), (Some(0), Some(5)), (Some(1), Some(MIN)), (Some(1), Some(MIN)), (Some(1), Some(MAX)), (Some(1), Some(MAX))]);
    let got = rows(&mut db, "SELECT id, SUM(k) OVER (PARTITION BY g) FROM t ORDER BY id");
    assert_eq!(ints(&got).iter().map(|r| r[1]).collect::<Vec<_>>(), [MAX, MAX, MAX, -2, -2, -2, -2]);
    let got = rows(&mut db, "SELECT id, SUM(k) OVER (ORDER BY id) FROM t WHERE g = 0 ORDER BY id");
    assert_eq!(ints(&got).iter().map(|r| r[1]).collect::<Vec<_>>(), [MAX, MAX - 5, MAX]);
    // Rows with the same key are one step, so the sum may leave the range inside it.
    let got = rows(&mut db, "SELECT id, SUM(k) OVER (ORDER BY g) FROM t WHERE g = 1 ORDER BY id");
    assert_eq!(ints(&got).iter().map(|r| r[1]).collect::<Vec<_>>(), [-2; 4]);
    // Here the second step is itself a value that does not fit.
    fails(&mut db, "SELECT id, SUM(k) OVER (ORDER BY id) FROM t WHERE g = 1");
    fails(&mut db, "SELECT SUM(k) OVER (PARTITION BY g) FROM t WHERE k > 0 AND g = 1");
    fails(&mut db, "SELECT SUM(k + 1) OVER (ORDER BY id) FROM t");
    fails(&mut db, "SELECT AVG(k * 2) OVER (ORDER BY id) FROM t");
}

#[test]
fn averages_do_not_wrap() {
    for (page_rows, workers) in [(4, 1), (4, 4), (4096, 1)] {
        let file = TempDb::new();
        let mut db = file.open(page_rows, workers);
        load(&mut db, &vec![(Some(1), Some(MAX)); 40]);
        db.checkpoint().unwrap();
        for sql in ["SELECT AVG(k) FROM t", "SELECT AVG(k) FROM t GROUP BY g", "SELECT AVG(k) FROM t GROUP BY g, s", "SELECT AVG(k) FROM t WHERE k <> 1", "SELECT AVG(k + 0) FROM t"] {
            match both(&mut db, sql).unwrap()[..] {
                [ref row] => assert_eq!(format!("{row:?}"), format!("{:?}", [Value::Real(MAX as f64)]), "{sql}"),
                ref other => panic!("{sql}: {other:?}"),
            }
        }
        fails(&mut db, "SELECT AVG(k + 1) FROM t");
    }
}

#[test]
fn failed_statements_change_nothing() {
    for (page_rows, stored, sync) in [(4, true, false), (4096, true, true), (4096, false, false)] {
        let file = TempDb::new();
        let opts = DbOptions { page_rows, parallel_workers: 1, sync_wal: sync, ..Default::default() };
        let mut db = Database::open_with_options(&file.0, opts).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, d INTEGER DEFAULT 3, CHECK (k * 2 <> 7))").unwrap();
        run(&mut db, "CREATE TABLE src (id INTEGER, k INTEGER)").unwrap();
        run(&mut db, &format!("INSERT INTO src VALUES (100, 1), (101, {MAX})")).unwrap();
        // The row that fails comes last, after others that would change.
        let half = MAX / 2;
        run(&mut db, &format!("INSERT INTO t (id, k) VALUES (1, 1), (2, 2), (3, 3), (4, 4), (5, 5), (6, {half})")).unwrap();
        if stored {
            db.checkpoint().unwrap();
        }
        let statements = [
            format!("UPDATE t SET k = k * 3"),
            format!("UPDATE t SET d = 1, k = k * 3"),
            format!("UPDATE t SET k = k + 1"),
            format!("UPDATE t SET d = -({MIN} + d - 3)"),
            format!("UPDATE t SET k = 9 WHERE k * 3 > 0"),
            format!("UPDATE t SET id = id + {}", MAX - 3),
            format!("DELETE FROM t WHERE k * 3 > 0"),
            format!("INSERT INTO t (id, k) VALUES (7, 7), (8, {MAX} + 1)"),
            format!("INSERT INTO t (id, k) VALUES (7, 7), (8, {MAX})"),
            format!("INSERT INTO t (id, k) SELECT id, k + 1 FROM src"),
            format!("INSERT INTO t (id, k) SELECT id, k FROM src"),
        ];
        let all = "SELECT id, k, d FROM t ORDER BY id";
        let before = ints(&rows(&mut db, all));
        assert_eq!(before.len(), 6);
        for sql in &statements {
            fails(&mut db, sql);
            assert_eq!(ints(&rows(&mut db, all)), before, "{sql}");
        }
        // The transaction goes on after the error, and keeps its other changes.
        run(&mut db, "BEGIN").unwrap();
        run(&mut db, "UPDATE t SET d = 4 WHERE id = 1").unwrap();
        let inside = ints(&rows(&mut db, all));
        assert_ne!(inside, before);
        for sql in &statements {
            fails(&mut db, sql);
            assert_eq!(ints(&rows(&mut db, all)), inside, "{sql}");
        }
        run(&mut db, "ROLLBACK").unwrap();
        assert_eq!(ints(&rows(&mut db, all)), before);
        run(&mut db, "BEGIN").unwrap();
        run(&mut db, "UPDATE t SET d = 5 WHERE id = 2").unwrap();
        fails(&mut db, &statements[0]);
        run(&mut db, "COMMIT").unwrap();
        // A row that WHERE removes does not stop the others.
        run(&mut db, "UPDATE t SET k = k * 3 WHERE k * 3 < 100 AND id < 6").unwrap();
        run(&mut db, "DELETE FROM t WHERE k * 3 = 9 AND id < 6").unwrap();
        let want: Vec<Vec<i64>> = vec![vec![2, 6, 5], vec![3, 9, 3], vec![4, 12, 3], vec![5, 15, 3], vec![6, half, 3]];
        assert_eq!(ints(&rows(&mut db, all)), want);
        drop(db);
        assert_eq!(ints(&rows(&mut file.open(page_rows, 1), all)), want, "after reopening");
    }
}
