//! Aggregates over joins, which `src/join_columns.rs` runs over columns.
//!
//! `SELECT DISTINCT` always takes the row path and joins the tables in the same order, so it is the
//! reference. Every query here names its group keys, so DISTINCT removes no row. Results must match
//! bit for bit, in the same order.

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

fn open(name: &str, workers: usize) -> (Database, TempDb) {
    let file = format!("squishdb_join_aggregates_{name}_{workers}_{}.sqdb", std::process::id());
    let file = TempDb(std::env::temp_dir().join(file));
    let opts = DbOptions { page_rows: 64, parallel_workers: workers, ..Default::default() };
    (Database::open_with_options(&file.0, opts).unwrap(), file)
}

fn run(db: &mut Database, sql: &str) -> Result<(Vec<String>, Vec<Vec<Value>>), String> {
    match db.execute(sql).map_err(|e| e.to_string())?.pop() {
        Some(QueryResult::Rows { columns, rows, .. }) => Ok((columns, rows)),
        other => panic!("Expected rows for `{sql}`, got {other:?}"),
    }
}

fn is_columnar(db: &mut Database, sql: &str) -> bool {
    match db.execute(&format!("EXPLAIN {sql}")).as_deref() {
        Ok([QueryResult::Message(plan)]) => plan.contains("COLUMNAR HASH AGGREGATE"),
        _ => false,
    }
}

/// Returns the number of rows, or `None` if the query fails on both paths.
fn check(db: &mut Database, sql: &str) -> Option<usize> {
    let rest = sql.strip_prefix("SELECT ").unwrap();
    let reference = format!("SELECT DISTINCT {rest}");
    assert!(!is_columnar(db, &reference));
    let (got, want) = (run(db, sql), run(db, &reference));
    // Debug keeps -0.0, the type and all digits of each value.
    assert_eq!(format!("{got:?}"), format!("{want:?}"), "{sql}");
    got.ok().map(|(_, rows)| rows.len())
}

/// `f` has the most rows. `one` has a row for each key, and `few` fits in the row buffer.
fn tables(db: &mut Database) {
    db.execute(
        "CREATE TABLE f (id INTEGER, a INTEGER, b INTEGER, r REAL, d TEXT, u TEXT, big INTEGER);
         CREATE TABLE one (id INTEGER PRIMARY KEY, g INTEGER, name TEXT, price REAL, raw BLOB);
         CREATE TABLE two (x INTEGER, y INTEGER, label TEXT, w REAL);
         CREATE TABLE few (k INTEGER, r REAL, t TEXT);",
    )
    .unwrap();
    let null = |n: i64, every: i64, v: Value| if n % every == 0 { Value::Null } else { v };
    let reals = [0.0, -0.0, f64::NAN, 0.1, 1e300, -2.7];
    let f = |i: i64| {
        let n = i * 7919 % 10_007;
        vec![
            Value::Integer(i),
            null(n, 11, Value::Integer(n % 700)),
            null(n, 7, Value::Integer(n % 23 - 3)),
            null(n, 9, Value::Real(if n % 5 == 0 { reals[n as usize % 6] } else { n as f64 / 7.0 })),
            null(n, 8, Value::Text(["", "a", "A", "\u{e9}"][n as usize % 4].into())),
            null(n, 13, Value::Text(format!("text {}", n % 1500))),
            Value::Integer(if i == 1999 { i64::MAX - 5 } else { 1 }),
        ]
    };
    let one = |i: i64| {
        let name = Value::Text(format!("name {}", i % 90));
        vec![Value::Integer(i), null(i, 6, Value::Integer(i % 12)), name, Value::Real(i as f64 / 3.0), Value::Blob(vec![i as u8])]
    };
    // Extreme keys, for which the range of a key does not fit in an integer.
    let two = |i: i64| {
        let x = if i < 2 { [i64::MIN, i64::MAX][i as usize] } else { i % 40 };
        let label = Value::Text(if i % 2 == 0 { "even".into() } else { format!("label {i}") });
        vec![null(i + 1, 10, Value::Integer(x)), Value::Integer(i % 23 - 3), label, null(i, 5, Value::Real(0.1 * i as f64))]
    };
    db.bulk_insert("f", (0..2000).map(f).collect()).unwrap();
    db.bulk_insert("one", (0..600).map(one).collect()).unwrap();
    db.bulk_insert("two", (0..300).map(two).collect()).unwrap();
    db.execute(
        "ALTER TABLE f ADD COLUMN late INTEGER DEFAULT 5;
         ALTER TABLE f ADD COLUMN gap TEXT;
         DELETE FROM f WHERE id BETWEEN 100 AND 300 OR id = 7;
         UPDATE f SET a = 3, d = 'new' WHERE id BETWEEN 1500 AND 1520;
         DELETE FROM one WHERE id = 50;
         INSERT INTO few VALUES (1, 0.5, 'x'), (2, NULL, 'y'), (2, 1.5, NULL), (NULL, 2.5, 'x'), (4, -0.0, 'z');
         INSERT INTO f VALUES (9000, 9, 2, 0.3, 'hot', 'hot', 1, 6, 'gap'), (9001, NULL, NULL, NULL, NULL, NULL, 1, NULL, NULL);
         INSERT INTO two VALUES (9, 2, 'hot', 0.7), (NULL, NULL, NULL, NULL);",
    )
    .unwrap();
}

const JOINS: &[&str] = &[
    "f JOIN one ON f.a = one.id",
    "one JOIN f ON one.id = f.a AND one.g = f.b",
    "f JOIN one ON f.a = one.id JOIN two ON two.y = f.b",
    "f JOIN two ON two.x = f.b JOIN few ON few.k = two.y",
    "few JOIN one ON few.k = one.g JOIN f ON f.a = one.id JOIN two ON two.x = f.a",
    "two JOIN one ON two.x = one.id",
    "f JOIN one ON f.a = one.id AND (f.r > one.price OR one.name LIKE '%7%')",
    "f JOIN few ON f.b = few.k AND f.r > few.r",
    "f AS f JOIN one ON f.a = one.id AND f.b * 3 > one.g",
];

#[test]
fn columns_match_rows() {
    for workers in [1, 4] {
        let (mut db, _file) = open("shapes", workers);
        tables(&mut db);
        let (mut columnar, mut filled) = (0, 0);
        for step in ["", "BEGIN; DELETE FROM f WHERE b = 4; UPDATE one SET g = 3 WHERE id < 40; INSERT INTO few VALUES (3, 0.1, 'tx')", "ROLLBACK", "CHECKPOINT"] {
            db.execute(step).unwrap();
            for join in JOINS {
                let mut sides = vec![("f", "f.d", "f.r"), ("one", "one.g", "one.price"), ("two", "two.label", "two.w"), ("few", "few.t", "few.r")];
                sides.retain(|(table, ..)| join.split([' ', '.']).any(|word| word == *table));
                for filter in ["", " WHERE {t}.{c} > 1", " WHERE f.d <> 'a' AND f.id < 1700", " WHERE f.id < 0"] {
                    let (t, key, real) = sides[sides.len() - 1];
                    let c = real.split('.').nth(1).unwrap();
                    let filter = filter.replace("{t}", t).replace("{c}", c);
                    if filter.contains("f.") && !join.contains("f.") {
                        continue;
                    }
                    let (_, other, sum) = sides[0];
                    for sql in [
                        format!("SELECT COUNT(*), SUM({real}), AVG({sum}), MIN({key}), MAX({other}) FROM {join}{filter}"),
                        format!("SELECT {key} AS k, COUNT(*) AS c, SUM({real} * {sum}), COUNT({sum}), COUNT(DISTINCT {other}) FROM {join}{filter} GROUP BY {key}"),
                        format!("SELECT {key}, {other}, SUM({sum}) AS s, MAX({real}) FROM {join}{filter} GROUP BY {other}, {key} HAVING COUNT(*) > 1 ORDER BY s DESC LIMIT 9 OFFSET 1"),
                    ] {
                        columnar += is_columnar(&mut db, &sql) as usize;
                        filled += check(&mut db, &sql).is_some_and(|rows| rows > 0) as usize;
                    }
                }
            }
        }
        assert!(columnar > 330 && filled > 250, "{columnar} over columns, {filled} with rows");
    }
}

#[test]
fn other_values_and_errors_match() {
    for workers in [1, 4] {
        let (mut db, _file) = open("values", workers);
        tables(&mut db);
        for (sql, columnar) in [
            // Names of both tables, aliases and expressions.
            ("SELECT x.id, COUNT(*), MIN(y.id) FROM one AS x JOIN one AS y ON x.id = y.g GROUP BY x.id", true),
            // Both sides have as many rows, so the order depends on which one the join hashes.
            ("SELECT y.id, COUNT(*) FROM one AS x JOIN one AS y ON x.id = y.g GROUP BY y.id", true),
            ("SELECT name AS n, SUM(late), MAX(gap), MIN(u) FROM f JOIN one ON a = one.id GROUP BY n ORDER BY n DESC", true),
            ("SELECT g + 1, CASE WHEN d = 'a' THEN 1 ELSE 0 END, COUNT(u) FROM f JOIN one ON a = one.id GROUP BY g + 1, CASE WHEN d = 'a' THEN 1 ELSE 0 END", true),
            ("SELECT 2 * SUM(r) / COUNT(*) AS x, 1 FROM f JOIN one ON a = one.id ORDER BY x", true),
            ("SELECT u, COUNT(*) FROM f JOIN one ON a = one.id GROUP BY u", true),
            ("SELECT g, LAST(d, f.id), FIRST(price, f.id) FROM f JOIN one ON a = one.id GROUP BY g", true),
            ("SELECT g, MAX(raw) FROM f JOIN one ON a = one.id GROUP BY g", true),
            ("SELECT r, COUNT(*) FROM f JOIN one ON a = one.id GROUP BY r", true),
            ("SELECT r, d, SUM(price) FROM f JOIN one ON a = one.id GROUP BY r, d ORDER BY r DESC, d", true),
            // Keys and joins that stay on the row path.
            ("SELECT raw, COUNT(*) FROM f JOIN one ON a = one.id GROUP BY raw", false),
            ("SELECT COUNT(*) FROM f JOIN one ON f.r = one.price", false),
            ("SELECT COUNT(*) FROM f JOIN one ON f.a = one.price", false),
            ("SELECT COUNT(*) FROM few AS x JOIN few AS y ON x.r = y.r", false),
            ("SELECT COUNT(*) FROM f JOIN one ON f.u = one.name", false),
            ("SELECT COUNT(*) FROM few JOIN one ON few.k < one.g", false),
            ("SELECT COUNT(*), SUM(two.w) FROM f JOIN one ON f.a = one.id AND f.r > one.price JOIN two ON two.y = f.b", false),
            ("SELECT COUNT(*), MAX(few.t) FROM f JOIN one ON f.a = one.id LEFT JOIN few ON few.k = one.g", false),
            ("SELECT COUNT(*), SUM(f.id) FROM f JOIN one ON f.a = one.id LEFT JOIN few ON few.k = one.g", false),
            ("SELECT COUNT(*) FROM f JOIN one ON f.a = one.id WHERE f.b IN (SELECT k FROM few)", true),
            ("SELECT COUNT(*), MAX(s.n) FROM f JOIN (SELECT id, name AS n FROM one) AS s ON f.a = s.id", false),
            // The largest value fits, and more than one of them does not.
            ("SELECT SUM(big) FROM f JOIN one ON a = one.id WHERE f.id <> 1999", true),
            ("SELECT f.id, SUM(big) FROM f JOIN one ON a = one.id GROUP BY f.id", true),
        ] {
            assert!(check(&mut db, sql).is_some_and(|rows| rows > 0), "{sql}");
            assert_eq!(is_columnar(&mut db, sql), columnar, "{sql}");
        }
        db.execute("UPDATE f SET a = 3 WHERE id = 1999").unwrap();
        for sql in [
            "SELECT SUM(big) FROM f JOIN one ON a = one.id",
            "SELECT SUM(big + 10) FROM f JOIN one ON a = one.id",
            "SELECT COUNT(*) FROM f JOIN one ON a = one.id AND f.big + 10 > one.g",
            "SELECT SUM(id) FROM f JOIN one ON a = one.id",
            "SELECT missing, COUNT(*) FROM f JOIN one ON a = one.id GROUP BY missing",
            "SELECT COUNT(*) FROM f JOIN one ON a = one.id WHERE missing = 1",
            "SELECT COUNT(*) FROM f JOIN one ON a = one.id WHERE id = 1",
        ] {
            assert_eq!(check(&mut db, sql), None, "{sql}");
        }
        // A row that the join or a condition removes causes no error.
        assert_eq!(check(&mut db, "SELECT SUM(big + 10) FROM f JOIN one ON a = one.id AND f.big < one.id + 9"), Some(1));
        assert_eq!(check(&mut db, "SELECT SUM(CASE WHEN f.big < 5 THEN f.big + 10 ELSE 0 END) FROM f JOIN one ON a = one.id"), Some(1));
        assert_eq!(check(&mut db, "SELECT COUNT(*) FROM f JOIN one ON a = one.id AND (f.big > one.g + 600 OR f.big + 10 > one.g)"), Some(1));
        db.execute("DELETE FROM one").unwrap();
        assert_eq!(check(&mut db, "SELECT COUNT(*), SUM(r), MIN(u) FROM f JOIN one ON a = one.id"), Some(1));
        assert_eq!(check(&mut db, "SELECT g, COUNT(*) FROM f JOIN one ON a = one.id GROUP BY g"), Some(0));
    }
}

const LEFT_JOINS: &[&str] = &[
    "f LEFT JOIN one ON f.a = one.id",
    "one LEFT JOIN f ON one.id = f.a",
    "one LEFT JOIN f ON one.id = f.a AND f.b = one.g AND f.u LIKE '%7%'",
    "two LEFT JOIN f ON two.y = f.b AND f.id < 900 AND f.d <> 'a'",
    "one LEFT JOIN few ON few.k = one.g AND few.t = 'x'",
    "few LEFT JOIN one ON one.g = few.k",
    "f LEFT JOIN two ON two.x = f.b AND two.y > 1000",
    "two LEFT JOIN one ON two.x = one.id",
];

#[test]
fn left_joins_match_rows() {
    for workers in [1, 4] {
        let (mut db, _file) = open("left", workers);
        tables(&mut db);
        for step in ["", "BEGIN; DELETE FROM f WHERE b = 4; UPDATE one SET g = 3 WHERE id < 40; INSERT INTO few VALUES (3, 0.1, 'tx')", "ROLLBACK", "CHECKPOINT"] {
            db.execute(step).unwrap();
            for join in LEFT_JOINS {
                let mut sides = vec![("f", "f.d", "f.r"), ("one", "one.name", "one.price"), ("two", "two.label", "two.w"), ("few", "few.t", "few.r")];
                sides.retain(|(table, ..)| join.split([' ', '.']).any(|word| word == *table));
                if !join.starts_with(sides[0].0) {
                    sides.swap(0, 1);
                }
                let ((_, left_text, left_real), (_, right_text, right_real)) = (sides[0], sides[1]);
                for filter in ["", " WHERE {l} > 0.5", " WHERE {r} IS NULL", " WHERE {l} > 0.5 AND ({r} > 1 OR {r} IS NULL)", " WHERE {l} < -1e301"] {
                    let filter = filter.replace("{l}", left_real).replace("{r}", right_real);
                    for sql in [
                        format!("SELECT COUNT(*), COUNT({right_real}), SUM({right_real}), AVG({left_real}), MIN({right_text}), MAX({left_text}) FROM {join}{filter}"),
                        format!("SELECT {right_text}, COUNT(*), SUM({right_real} * {left_real}), COUNT(DISTINCT {left_text}) FROM {join}{filter} GROUP BY {right_text}"),
                        format!("SELECT {right_real}, {left_text}, COUNT({right_text}) AS c FROM {join}{filter} GROUP BY {left_text}, {right_real} ORDER BY c DESC LIMIT 9"),
                    ] {
                        let some = check(&mut db, &sql).is_some_and(|rows| rows > 0);
                        assert!(some || filter.contains("WHERE"), "{sql}");
                        assert!(is_columnar(&mut db, &sql), "{sql}");
                    }
                }
            }
        }
        for (sql, columnar) in [
            ("SELECT c, COUNT(*) FROM (SELECT one.id, COUNT(f.id) AS c FROM one LEFT JOIN f ON one.id = f.a GROUP BY one.id) AS s GROUP BY c", false),
            ("SELECT x.id, SUM(y.id), MAX(raw) FROM one AS x LEFT JOIN (SELECT id, g FROM one) AS y ON x.id = y.g GROUP BY x.id", false),
            ("SELECT x.id, SUM(y.id), MAX(y.raw) FROM one AS x LEFT JOIN one AS y ON x.id = y.g GROUP BY x.id", true),
            ("SELECT SUM(late), MAX(gap), MIN(raw) FROM one LEFT JOIN f ON a = one.id AND f.id > 1990", true),
            ("SELECT COUNT(*) FROM few LEFT JOIN one ON few.k = one.id WHERE 1 = 1", true),
            ("SELECT COUNT(*) FROM few LEFT JOIN one ON few.k = one.id AND 1 = 0", false),
            ("SELECT COUNT(*) FROM few LEFT JOIN one ON few.k = one.id AND few.t = 'x'", false),
            ("SELECT COUNT(*) FROM few LEFT JOIN one ON few.k < one.id", false),
            ("SELECT COUNT(*) FROM f LEFT JOIN one ON f.r = one.price", false),
            ("SELECT COUNT(*) FROM f LEFT JOIN one ON f.a = one.id LEFT JOIN few ON few.k = one.g", false),
            ("SELECT COUNT(*) FROM f LEFT JOIN one ON f.a = one.id JOIN few ON few.k = one.g", false),
            // The condition that removes the row with the overflow runs first only if it is simple.
            ("SELECT SUM(f.big + 10) FROM one LEFT JOIN f ON f.a = one.id AND f.big + 10 < 100 AND f.id <> 1999", true),
            ("SELECT SUM(f.big + 10) FROM one LEFT JOIN f ON f.a = one.id AND f.big + 10 < 100 AND f.id + 0 <> 1999", false),
        ] {
            assert!(check(&mut db, sql).is_some_and(|rows| rows > 0), "{sql}");
            assert_eq!(is_columnar(&mut db, sql), columnar, "{sql}");
        }
        db.execute("UPDATE f SET a = 3 WHERE id = 1999").unwrap();
        for sql in [
            "SELECT SUM(big) FROM f LEFT JOIN one ON a = one.id",
            "SELECT COUNT(*) FROM one LEFT JOIN f ON a = one.id AND f.big + 10 > 0",
            "SELECT COUNT(*) FROM one LEFT JOIN f ON a = one.id WHERE f.big + 10 > 0",
            "SELECT COUNT(*) FROM f LEFT JOIN one ON a = one.id WHERE f.big + 10 > 0",
            "SELECT SUM(id) FROM f LEFT JOIN one ON a = one.id",
            "SELECT COUNT(*) FROM f LEFT JOIN one ON a = one.id WHERE missing = 1",
            "SELECT COUNT(*) FROM f LEFT JOIN f ON a = id",
            "SELECT COUNT(*) FROM f AS x LEFT JOIN one AS x ON a = g",
            "SELECT COUNT(*) FROM few LEFT JOIN one ON few.k = one.id WHERE few.k + 9223372036854775807 > 0",
        ] {
            assert_eq!(check(&mut db, sql), None, "{sql}");
        }
        // A name of WITH hides the table.
        let with = |distinct| format!("WITH few AS (SELECT id AS k FROM one) SELECT {distinct} COUNT(few.k) FROM f LEFT JOIN few ON few.k = f.a");
        assert_eq!(format!("{:?}", run(&mut db, &with(""))), format!("{:?}", run(&mut db, &with("DISTINCT"))));
        // Each side without rows.
        db.execute("DELETE FROM one").unwrap();
        assert_eq!(check(&mut db, "SELECT u, COUNT(*), COUNT(g), MAX(name) FROM f LEFT JOIN one ON a = one.id GROUP BY u"), Some(1155));
        assert_eq!(check(&mut db, "SELECT COUNT(*), SUM(r) FROM one LEFT JOIN f ON a = one.id"), Some(1));
        assert_eq!(check(&mut db, "SELECT name, COUNT(*) FROM one LEFT JOIN f ON a = one.id GROUP BY name"), Some(0));
    }
}

#[test]
fn a_join_respects_the_memory_limit() {
    let (mut db, _file) = open("memory", 4);
    tables(&mut db);
    for sql in [
        "SELECT u, COUNT(*), MAX(label) FROM f JOIN two ON two.y = f.b GROUP BY u ORDER BY u",
        // `one` has one row for each key.
        "SELECT COUNT(*), SUM(price), SUM(r) FROM f JOIN one ON f.a = one.id",
        "SELECT COUNT(*), COUNT(price) FROM f LEFT JOIN one ON f.a = one.id",
    ] {
        db.set_memory_limit(None);
        assert!(is_columnar(&mut db, sql));
        let want = format!("{:?}", run(&mut db, sql).unwrap());
        let (mut fits, mut fails) = (0, 0);
        for kib in (4..64).step_by(4).chain((64..4096).step_by(64)) {
            db.set_memory_limit(Some(kib << 10));
            match run(&mut db, sql) {
                Ok(got) => {
                    assert_eq!(format!("{got:?}"), want);
                    fits += 1;
                }
                Err(err) => {
                    assert!(err.contains("memory_limit"), "{err}");
                    fails += 1;
                }
            }
        }
        assert!(fits > 5 && fails > 0, "{fits} {fails} {sql}");
    }
    // Every row pairs with every row.
    db.set_memory_limit(Some(8 << 20));
    db.execute("UPDATE f SET late = 1; ").unwrap();
    let err = run(&mut db, "SELECT COUNT(*) FROM f AS x JOIN f AS y ON x.late = y.late JOIN f AS z ON z.late = y.late").unwrap_err();
    assert!(err.contains("memory_limit"), "{err}");
}

#[test]
fn tables_of_few_pages_match_rows() {
    for workers in [1, 4] {
        let (mut db, _file) = open("few_pages", workers);
        db.execute(
            "CREATE TABLE a (id INTEGER, k INTEGER, r REAL, t TEXT);
             CREATE TABLE b (k INTEGER, r REAL, t TEXT, raw BLOB);",
        )
        .unwrap();
        let reals = [0.0, -0.0, f64::NAN, 0.1, 1e300, -2.7];
        let null = |i: i64, every: i64, v: Value| if i % every == 0 { Value::Null } else { v };
        let a = |i: i64| {
            let text = Value::Text(format!("t{}", i % 9));
            vec![Value::Integer(i), null(i, 7, Value::Integer(i % 50)), Value::Real(reals[i as usize % 6]), null(i, 5, text)]
        };
        let b = |i: i64| {
            let key = if i == 49 { i64::MIN } else { i };
            let text = Value::Text(format!("name {}", i % 4));
            vec![null(i, 10, Value::Integer(key)), null(i, 3, Value::Real(i as f64 / 3.0)), text, Value::Blob(vec![i as u8; 3])]
        };
        db.bulk_insert("a", (0..150).map(a).collect()).unwrap();
        db.bulk_insert("b", (0..60).map(b).collect()).unwrap();

        // Stages: pages only, changed rows, a new column with buffered rows, an open transaction.
        let stages = [
            "",
            "DELETE FROM a WHERE id < 5; DELETE FROM b WHERE k = 12; UPDATE b SET r = -0.0 WHERE k = 13;",
            "ALTER TABLE b ADD COLUMN extra INTEGER;
             INSERT INTO b VALUES (14, 1.5, 'new', NULL, 7), (NULL, NULL, NULL, NULL, 8);
             INSERT INTO a VALUES (200, 14, NULL, 'x');",
            "BEGIN; DELETE FROM a WHERE k = 20; INSERT INTO b VALUES (21, 2.5, 'open', NULL, 9);",
        ];
        for (n, stage) in stages.iter().enumerate() {
            if !stage.is_empty() {
                db.execute(stage).unwrap();
            }
            for query in [
                "SELECT * FROM a JOIN b ON a.k = b.k ORDER BY a.id, b.t",
                "SELECT a.id, b.t, b.raw FROM a JOIN b ON a.k = b.k WHERE b.r > 2 AND a.t <> 't1' ORDER BY a.id, b.t",
                "SELECT a.id, b.* FROM a LEFT JOIN b ON a.k = b.k ORDER BY a.id, b.t",
                "SELECT COUNT(*), SUM(a.id), MIN(b.r), MAX(b.t) FROM a JOIN b ON a.k = b.k",
                "SELECT b.t, COUNT(a.r), SUM(b.r), AVG(b.r) FROM a JOIN b ON a.k = b.k GROUP BY b.t ORDER BY b.t",
                "SELECT a.t, COUNT(b.k), MAX(b.r) FROM a LEFT JOIN b ON a.k = b.k AND b.r < 9 GROUP BY a.t ORDER BY a.t",
                "SELECT COUNT(*) FROM a JOIN b ON a.k = b.k WHERE b.k = -5",
            ] {
                // A subquery gives the join finished rows.
                let (from, rest) = query.split_once("FROM a").unwrap();
                let rest = rest.replacen("JOIN b", "JOIN (SELECT * FROM b) AS b", 1);
                let reference = format!("{from}FROM (SELECT * FROM a) AS a{rest}");
                let (got, want) = (run(&mut db, query).unwrap(), run(&mut db, &reference).unwrap());
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "stage {n}: {query}");
            }
        }
        db.execute("ROLLBACK").unwrap();
    }
}

/// `few` has one row for each key unless a case repeats one, so a key is a position in the hash
/// table. `many` looks up keys around the ends of that table, and wraps past an end of INTEGER.
#[test]
fn keys_around_the_ends_of_the_hash_table_match_rows() {
    // First key of `few`, distance between two keys, number of keys, and one more key.
    let cases: [(i64, i64, i64, Option<i64>); 9] = [
        (100, 1, 50, None),
        (100, 1, 50, Some(120)),
        // The range is above 4 times the rows, and below or above the number of lookups.
        (-40, 9, 60, None),
        (-40, 100, 60, None),
        (i64::MIN, 1, 40, None),
        (i64::MAX - 39, 1, 40, None),
        (i64::MAX, 0, 1, None),
        (i64::MIN, 0, 1, Some(i64::MAX)),
        (0, 7, 45, Some(3)),
    ];
    for workers in [1, 4] {
        for (n, &(first, step, len, more)) in cases.iter().enumerate() {
            let (mut db, _file) = open(&format!("ends_{n}"), workers);
            db.execute(
                "CREATE TABLE many (id INTEGER, k INTEGER, r REAL);
                 CREATE TABLE few (k INTEGER, name TEXT, w REAL);",
            )
            .unwrap();
            let last = first + step * (len - 1);
            let key = |i: i64| match i % 16 {
                0 => first.wrapping_sub(1),
                1 => last.wrapping_add(1),
                2 => i64::MIN,
                3 => i64::MAX,
                _ => first.wrapping_add(i * 7919 % (step * len + 5)),
            };
            // The first pages have no NULL.
            let many = |i: i64| {
                let k = if i > 3000 && i % 13 == 0 { Value::Null } else { Value::Integer(key(i)) };
                vec![Value::Integer(i), k, Value::Real(0.1 * i as f64)]
            };
            db.bulk_insert("many", (0..6000).map(many).collect()).unwrap();
            // The rows of `few` are not in the order of the key.
            let keys = (0..len).map(|i| first + step * (len - 1 - i)).chain(more);
            let few = |(i, k): (usize, i64)| {
                vec![Value::Integer(k), Value::Text(format!("name {}", i % 7)), Value::Real(i as f64 / 3.0)]
            };
            db.bulk_insert("few", keys.enumerate().map(few).collect()).unwrap();

            for change in [
                "",
                "INSERT INTO few VALUES (NULL, 'none', 0.5)",
                "DELETE FROM many WHERE id BETWEEN 200 AND 330 OR id = 5000; INSERT INTO many VALUES (9000, 107, 0.3), (9001, NULL, 0.7)",
            ] {
                db.execute(change).unwrap();
                let mut filled = 0;
                for join in ["many JOIN few ON many.k = few.k", "few LEFT JOIN many ON few.k = many.k", "many LEFT JOIN few ON many.k = few.k"] {
                    for sql in [
                        format!("SELECT COUNT(*) FROM {join}"),
                        format!("SELECT COUNT(*), SUM(many.r), SUM(many.id) FROM {join}"),
                        format!("SELECT COUNT(few.k), SUM(few.w), MIN(few.name) FROM {join}"),
                        format!("SELECT few.name, COUNT(*), SUM(many.r * few.w), MAX(many.k) FROM {join} WHERE many.id > 70 GROUP BY few.name"),
                    ] {
                        assert!(is_columnar(&mut db, &sql), "{sql}");
                        filled += check(&mut db, &sql).unwrap();
                    }
                }
                assert!(filled > 9, "case {n}");
            }
        }
    }
}

/// An empty side, and an INTEGER key against a REAL one, which the hash table over columns does not
/// take. The reference joins subqueries, which are finished rows.
#[test]
fn empty_sides_and_real_keys_match_rows() {
    for workers in [1, 4] {
        let (mut db, _file) = open("empty_real", workers);
        db.execute("CREATE TABLE a (id INTEGER, k INTEGER, r REAL); CREATE TABLE b (k INTEGER, r REAL, t TEXT)").unwrap();
        let null = |i: i64, every: i64, v: Value| if i % every == 0 { Value::Null } else { v };
        let big = 1i64 << 53;
        let a = |i: i64| {
            let k = [i % 90, big, big + 1, -(i % 9)][if i % 40 < 37 { 0 } else { i as usize % 40 - 36 }];
            vec![Value::Integer(i), null(i, 11, Value::Integer(k)), null(i, 13, Value::Real((i % 90) as f64 / 2.0))]
        };
        let b = |i: i64| {
            let r = [i as f64, i as f64 + 0.5, big as f64, -0.0, f64::NAN][if i < 80 { 0 } else { i as usize % 5 }];
            vec![null(i, 10, Value::Integer(i)), null(i, 7, Value::Real(r)), Value::Text(format!("t{}", i % 5))]
        };
        db.bulk_insert("a", (0..900).map(a).collect()).unwrap();
        db.bulk_insert("b", (0..100).map(b).collect()).unwrap();
        // Pages, an empty `b`, a `b` that is only buffered, and an empty `a`.
        for (n, stage) in ["", "DELETE FROM b", "INSERT INTO b VALUES (3, 4.0, 'x'), (NULL, NULL, 'y')", "DELETE FROM a"].iter().enumerate() {
            db.execute(stage).unwrap();
            let mut filled = 0;
            for join in ["JOIN", "LEFT JOIN"] {
                for (left, right) in [("a", "b"), ("b", "a")] {
                    for on in ["a.k = b.k", "a.k = b.r", "a.r = b.k", "a.r = b.r", "a.k = b.k AND a.r = b.r"] {
                        for items in ["COUNT(*)", "COUNT(a.id), COUNT(b.t), SUM(a.id), MIN(b.t), MAX(b.r)", "*"] {
                            let order = if items == "*" { " ORDER BY a.id, b.t, b.k, b.r" } else { "" };
                            let sql = format!("SELECT {items} FROM {left} {join} {right} ON {on}{order}");
                            let reference = format!(
                                "SELECT {items} FROM (SELECT * FROM {left}) AS {left} {join} (SELECT * FROM {right}) AS {right} ON {on}{order}"
                            );
                            let (got, want) = (run(&mut db, &sql).unwrap(), run(&mut db, &reference).unwrap());
                            assert_eq!(format!("{got:?}"), format!("{want:?}"), "stage {n}: {sql}");
                            filled += usize::from(items == "*" && !got.1.is_empty());
                        }
                    }
                }
            }
            assert!(filled >= [18, 5, 5, 5][n], "stage {n}: {filled}");
        }
    }
}
