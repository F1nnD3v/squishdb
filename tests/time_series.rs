//! Tests for TIME_BUCKET, NOW, FIRST, LAST, and INSERT ... SELECT rollups.

use std::path::{Path, PathBuf};

use squishdb::types::{CheckConstraint, ColumnDef, ColumnType, Value};
use squishdb::{Database, QueryResult};

/// `Value` has no `PartialEq`, so compare debug renderings.
macro_rules! assert_dbg {
    ($a:expr, $b:expr $(, $($arg:tt)+)?) => {
        assert_eq!(format!("{:?}", $a), format!("{:?}", $b) $(, $($arg)+)?)
    };
}

fn temp_db(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("squishdb_ts_{}_{}.sqdb", name, std::process::id()));
    cleanup(&p);
    p
}

fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in [
        "-wal",
        ".lock",
        "-mvcc.commit.lock",
        "-mvcc.snap.lock",
        "-mvcc.log",
        ".vacuum",
    ] {
        let mut os = path.as_os_str().to_os_string();
        os.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(os));
    }
}

fn query(db: &mut Database, sql: &str) -> (Vec<String>, Vec<Vec<Value>>) {
    let res = db.execute(sql).unwrap_or_else(|e| panic!("{}: {}", sql, e));
    for r in res.into_iter().rev() {
        if let QueryResult::Rows { columns, rows } = r {
            return (columns, rows);
        }
    }
    panic!("No rows for {}", sql);
}

/// Opens a database with a one-row table `one`, since SELECT needs a FROM clause.
fn open_with_one(p: &Path) -> Database {
    let mut db = Database::open(p).unwrap();
    db.execute("CREATE TABLE IF NOT EXISTS one (x INTEGER)")
        .unwrap();
    if let Value::Integer(0) = scalar(&mut db, "SELECT COUNT(*) FROM one") {
        db.execute("INSERT INTO one VALUES (1)").unwrap();
    }
    db
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    query(db, sql).1
}

fn scalar(db: &mut Database, sql: &str) -> Value {
    let r = rows(db, sql);
    assert_dbg!(r.len(), 1, "{}", sql);
    r[0][0].clone()
}

fn err(db: &mut Database, sql: &str) -> String {
    match db.execute(sql) {
        Ok(r) => panic!("expected error for {}, got {:?}", sql, r),
        Err(e) => e.to_string(),
    }
}

fn i(v: i64) -> Value {
    Value::Integer(v)
}

fn r(v: f64) -> Value {
    Value::Real(v)
}

/// Ticks in milliseconds across three one-minute buckets, with a duplicate timestamp
/// at the end of the first minute.
fn load_ticks(db: &mut Database) {
    db.execute(
        "CREATE TABLE ticks (ts INTEGER NOT NULL, price REAL, volume INTEGER) CLUSTER BY (ts);
         INSERT INTO ticks VALUES
           (60000, 10.0, 1), (60500, 12.0, 2), (119999, 9.0, 3), (119999, 11.0, 4),
           (120000, 20.0, 5), (150000, 21.0, 6),
           (240000, 30.0, 7);",
    )
    .unwrap();
}

#[test]
fn time_bucket_floors_integer_timestamps() {
    let p = temp_db("floor");
    let mut db = open_with_one(&p);
    assert_dbg!(
        scalar(&mut db, "SELECT TIME_BUCKET(60, 125) FROM one"),
        i(120)
    );
    assert_dbg!(
        scalar(&mut db, "SELECT TIME_BUCKET(60, 120) FROM one"),
        i(120)
    );
    // Pre-1970 timestamps floor toward negative infinity.
    assert_dbg!(
        scalar(&mut db, "SELECT TIME_BUCKET(60, -1) FROM one"),
        i(-60)
    );
    assert_dbg!(
        scalar(&mut db, "SELECT TIME_BUCKET(60, -60) FROM one"),
        i(-60)
    );
    // Extreme values do not overflow.
    // The bucket below i64::MIN does not exist, so the call fails instead of wrapping.
    assert_dbg!(
        scalar(
            &mut db,
            "SELECT TIME_BUCKET(1024, -9223372036854775808) FROM one"
        ),
        i(i64::MIN)
    );
    let e = err(
        &mut db,
        "SELECT TIME_BUCKET(1000, -9223372036854775808) FROM one",
    );
    assert!(e.contains("out of range"), "{}", e);
    assert_dbg!(
        scalar(
            &mut db,
            "SELECT TIME_BUCKET(7, 9223372036854775807) FROM one"
        ),
        i(i64::MAX - i64::MAX.rem_euclid(7))
    );
    assert_dbg!(
        scalar(&mut db, "SELECT TIME_BUCKET(60, NULL) FROM one"),
        Value::Null
    );
    assert_dbg!(
        scalar(&mut db, "SELECT TIME_BUCKET(NULL, 5) FROM one"),
        Value::Null
    );
    drop(db);
    cleanup(&p);
}

#[test]
fn time_bucket_duration_strings_and_units() {
    let p = temp_db("durations");
    let mut db = open_with_one(&p);
    let cases: &[(&str, i64)] = &[
        // Seconds is the default unit.
        ("TIME_BUCKET('5m', 1000)", 900),
        ("TIME_BUCKET('5 minutes', 1000)", 900),
        ("TIME_BUCKET('1 hour', 7300)", 7200),
        ("TIME_BUCKET('1d', 90000)", 86400),
        ("TIME_BUCKET('1w', 700000)", 604800),
        ("TIME_BUCKET('15s', 31)", 30),
        // Millisecond, microsecond and nanosecond timestamps.
        ("TIME_BUCKET('1m', 125000, 'ms')", 120000),
        ("TIME_BUCKET('500ms', 1250, 'ms')", 1000),
        ("TIME_BUCKET('1s', 2500000, 'us')", 2000000),
        ("TIME_BUCKET('1ms', 2500000, 'ns')", 2000000),
        ("TIME_BUCKET('1m', 125000, 'MS')", 120000),
    ];
    for (expr, want) in cases {
        let sql = format!("SELECT {} FROM one", expr);
        assert_dbg!(scalar(&mut db, &sql), i(*want), "{}", expr);
    }
    drop(db);
    cleanup(&p);
}

#[test]
fn time_bucket_rejects_bad_arguments() {
    let p = temp_db("bad_args");
    let mut db = open_with_one(&p);
    let cases: &[(&str, &str)] = &[
        ("TIME_BUCKET(0, 5)", "positive"),
        ("TIME_BUCKET(-60, 5)", "positive"),
        ("TIME_BUCKET('1 month', 5)", "unit"),
        ("TIME_BUCKET('abc', 5)", "Invalid duration"),
        ("TIME_BUCKET('', 5)", "Invalid duration"),
        ("TIME_BUCKET('500ms', 5)", "whole number"),
        ("TIME_BUCKET(60, 1.5)", "INTEGER"),
        ("TIME_BUCKET(60, 'x')", "INTEGER"),
        ("TIME_BUCKET(1.5, 5)", "width"),
        ("TIME_BUCKET('1m', 5, 'minutes')", "timestamp unit"),
        ("TIME_BUCKET('1m', 5, 1)", "string"),
        ("TIME_BUCKET('99999999999999999999d', 5)", "range"),
        (
            "TIME_BUCKET('999999999999999999999999999999w', 5)",
            "out of range",
        ),
        (
            "TIME_BUCKET('9999999999999999999999999999999999999999d', 5)",
            "Invalid duration",
        ),
        ("TIME_BUCKET('100000000000000d', 5, 'ns')", "out of range"),
        ("TIME_BUCKET(60)", "2 to 3 arguments"),
        ("TIME_BUCKET(60, 1, 's', 4)", "2 to 3 arguments"),
        ("NOW('s', 1)", "0 to 1 arguments"),
        ("NOW('days')", "timestamp unit"),
    ];
    for (expr, needle) in cases {
        let sql = format!("SELECT {} FROM one", expr);
        let e = err(&mut db, &sql);
        assert!(e.contains(needle), "{} -> {}", expr, e);
    }
    drop(db);
    cleanup(&p);
}

#[test]
fn ohlc_downsample_with_first_last_and_group_by_alias() {
    let p = temp_db("ohlc");
    let mut db = open_with_one(&p);
    load_ticks(&mut db);
    let (cols, got) = query(
        &mut db,
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS bucket,
                FIRST(price, ts) AS open, MAX(price) AS high,
                MIN(price) AS low, LAST(price, ts) AS close,
                SUM(volume) AS volume, COUNT(*) AS n
         FROM ticks GROUP BY bucket ORDER BY bucket",
    );
    assert_dbg!(
        cols,
        ["bucket", "open", "high", "low", "close", "volume", "n"]
    );
    assert_dbg!(
        got,
        vec![
            // Two ticks share ts 119999. LAST takes the later insert (11.0).
            vec![i(60000), r(10.0), r(12.0), r(9.0), r(11.0), i(10), i(4)],
            vec![i(120000), r(20.0), r(21.0), r(20.0), r(21.0), i(11), i(2)],
            // The empty bucket at 180000 is absent. Gap filling is not implemented.
            vec![i(240000), r(30.0), r(30.0), r(30.0), r(30.0), i(7), i(1)],
        ]
    );

    // Same query grouped by the expression instead of the alias, with HAVING on an alias.
    let got = rows(
        &mut db,
        "SELECT TIME_BUCKET(60000, ts) AS b, COUNT(*) AS n FROM ticks
         GROUP BY TIME_BUCKET(60000, ts) HAVING n > 1 ORDER BY b DESC",
    );
    assert_dbg!(got, vec![vec![i(120000), i(2)], vec![i(60000), i(4)]]);

    // Default column label when there is no alias.
    let (cols, _) = query(
        &mut db,
        "SELECT TIME_BUCKET(60000, ts), FIRST(price, ts) FROM ticks GROUP BY TIME_BUCKET(60000, ts)",
    );
    assert_dbg!(cols, ["TIME_BUCKET(60000, ts)", "FIRST(price, ts)"]);
    drop(db);
    cleanup(&p);
}

#[test]
fn first_last_skip_null_timestamps_and_keep_null_values() {
    let p = temp_db("first_last_nulls");
    let mut db = open_with_one(&p);
    db.execute(
        "CREATE TABLE s (g INTEGER, ts INTEGER, v TEXT);
         INSERT INTO s VALUES (1, NULL, 'no-ts'), (1, 5, 'b'), (1, 3, NULL), (1, 9, 'z'),
                              (2, NULL, 'only-null-ts'),
                              (3, 4, 'x'), (3, 4, 'y');",
    )
    .unwrap();
    let got = rows(
        &mut db,
        "SELECT g, FIRST(v, ts), LAST(v, ts) FROM s GROUP BY g ORDER BY g",
    );
    assert_dbg!(
        got,
        vec![
            // The row with the smallest ts has a NULL value, and FIRST returns it.
            vec![i(1), Value::Null, Value::Text("z".into())],
            vec![i(2), Value::Null, Value::Null],
            // On equal timestamps, FIRST keeps the earlier row and LAST keeps the later row.
            vec![i(3), Value::Text("x".into()), Value::Text("y".into())],
        ]
    );
    // Without GROUP BY, over an empty set.
    let got = rows(
        &mut db,
        "SELECT FIRST(v, ts), LAST(v, ts) FROM s WHERE g = 99",
    );
    assert_dbg!(got, vec![vec![Value::Null, Value::Null]]);
    // Wrong arity is a parse error.
    assert!(err(&mut db, "SELECT FIRST(v) FROM s").contains("Comma"));
    drop(db);
    cleanup(&p);
}

#[test]
fn group_by_prefers_real_column_over_alias() {
    let p = temp_db("alias_shadow");
    let mut db = open_with_one(&p);
    db.execute(
        "CREATE TABLE t (ts INTEGER, b INTEGER);
         INSERT INTO t VALUES (1, 7), (2, 8), (61, 8);",
    )
    .unwrap();
    // `b` is a real column, so GROUP BY b groups by the column (7 and 8), not by the
    // alias (buckets 0 and 60). Grouping by the alias would return [60, 1].
    let got = rows(
        &mut db,
        "SELECT TIME_BUCKET(60, ts) AS bucket_of_b, COUNT(*) FROM t GROUP BY b ORDER BY 2",
    );
    assert_dbg!(got, vec![vec![i(0), i(1)], vec![i(0), i(2)]]);
    let got = rows(
        &mut db,
        "SELECT TIME_BUCKET(60, ts) AS b, COUNT(*) FROM t GROUP BY b ORDER BY 2",
    );
    assert_dbg!(got, vec![vec![i(0), i(1)], vec![i(0), i(2)]]);
    // A GROUP BY alias that names an aggregate fails instead of grouping silently.
    assert!(db
        .execute("SELECT COUNT(*) AS c FROM t GROUP BY c")
        .is_err());
    drop(db);
    cleanup(&p);
}

#[test]
fn insert_select_materializes_rollup_and_survives_reopen() {
    let p = temp_db("rollup");
    {
        let mut db = open_with_one(&p);
        load_ticks(&mut db);
        db.execute(
            "CREATE TABLE candles_1m (bucket INTEGER PRIMARY KEY, open REAL, high REAL,
                                      low REAL, close REAL, volume INTEGER, note TEXT DEFAULT 'auto')",
        )
        .unwrap();
        let res = db
            .execute(
                "INSERT INTO candles_1m (bucket, open, high, low, close, volume)
                 SELECT TIME_BUCKET('1m', ts, 'ms') AS b, FIRST(price, ts), MAX(price),
                        MIN(price), LAST(price, ts), SUM(volume)
                 FROM ticks GROUP BY b",
            )
            .unwrap();
        assert!(matches!(res[0], QueryResult::Affected(3)), "{:?}", res);

        // The primary key rejects a second run over the same buckets, and the failed
        // statement leaves the table unchanged.
        assert!(db
            .execute(
                "INSERT INTO candles_1m (bucket, open, high, low, close, volume)
                 SELECT TIME_BUCKET('1m', ts, 'ms') AS b, FIRST(price, ts), MAX(price),
                        MIN(price), LAST(price, ts), SUM(volume)
                 FROM ticks GROUP BY b",
            )
            .is_err());
        assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM candles_1m"), i(3));
    }
    let mut db = open_with_one(&p);
    let got = rows(
        &mut db,
        "SELECT bucket, close, volume, note FROM candles_1m ORDER BY bucket",
    );
    assert_dbg!(
        got,
        vec![
            vec![i(60000), r(11.0), i(10), Value::Text("auto".into())],
            vec![i(120000), r(21.0), i(11), Value::Text("auto".into())],
            vec![i(240000), r(30.0), i(7), Value::Text("auto".into())],
        ]
    );
    drop(db);
    cleanup(&p);
}

#[test]
fn insert_select_edge_cases() {
    let p = temp_db("insert_select_edges");
    let mut db = open_with_one(&p);
    db.execute(
        "CREATE TABLE a (x INTEGER, y TEXT);
         INSERT INTO a VALUES (1, 'one'), (2, 'two');
         CREATE TABLE b (x INTEGER NOT NULL, y TEXT);",
    )
    .unwrap();

    // Column count mismatch.
    let e = err(&mut db, "INSERT INTO b SELECT x FROM a");
    assert!(e.contains("column count mismatch"), "{}", e);
    // Unknown and duplicate target columns.
    assert!(err(&mut db, "INSERT INTO b (nope) SELECT x FROM a").contains("Unknown column"));
    assert!(err(&mut db, "INSERT INTO b (x, x) SELECT x, x FROM a").contains("Duplicate"));
    // NOT NULL still applies to selected rows.
    assert!(db.execute("INSERT INTO b SELECT NULL, y FROM a").is_err());
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM b"), i(0));
    // Empty SELECT inserts nothing.
    let res = db
        .execute("INSERT INTO b SELECT x, y FROM a WHERE x > 100")
        .unwrap();
    assert!(matches!(res[0], QueryResult::Affected(0)), "{:?}", res);
    // CTE source.
    db.execute("INSERT INTO b WITH c AS (SELECT x * 10 AS x, y FROM a) SELECT x, y FROM c")
        .unwrap();
    assert_dbg!(scalar(&mut db, "SELECT SUM(x) FROM b"), i(30));
    // Self-insert reads a snapshot taken before the first write and terminates.
    db.execute("INSERT INTO a SELECT x + 2, y FROM a").unwrap();
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM a"), i(4));
    // Rolled-back rollups disappear.
    db.execute("BEGIN; INSERT INTO b SELECT x, y FROM a; ROLLBACK;")
        .unwrap();
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM b"), i(2));
    drop(db);

    // Read-only handles refuse the write even when the SELECT is empty.
    let mut ro = Database::open_readonly(&p).unwrap();
    assert!(ro
        .execute("INSERT INTO b SELECT x, y FROM a WHERE x > 100")
        .is_err());
    drop(ro);
    cleanup(&p);
}

#[test]
fn retention_delete_with_now_and_bucket_filters() {
    let p = temp_db("retention");
    let mut db = open_with_one(&p);
    db.execute("CREATE TABLE m (ts INTEGER, v INTEGER) CLUSTER BY (ts)")
        .unwrap();
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let day = 86_400_000i64;
    for (k, age_days) in [40i64, 31, 29, 1, 0].iter().enumerate() {
        db.execute_params(
            "INSERT INTO m VALUES (?, ?)",
            &[i(now_ms - age_days * day), i(k as i64)],
        )
        .unwrap();
    }
    // NOW() units agree with the system clock.
    let now_s = match scalar(&mut db, "SELECT NOW() FROM one") {
        Value::Integer(v) => v,
        other => panic!("{:?}", other),
    };
    assert!((now_s - now_ms / 1000).abs() <= 5);
    let now_db_ms = match scalar(&mut db, "SELECT NOW('ms') FROM one") {
        Value::Integer(v) => v,
        other => panic!("{:?}", other),
    };
    assert!((now_db_ms - now_ms).abs() <= 5_000);

    // Keep 30 days.
    let res = db
        .execute("DELETE FROM m WHERE ts < NOW('ms') - 30 * 86400000")
        .unwrap();
    assert!(matches!(res[0], QueryResult::Affected(2)), "{:?}", res);
    assert_dbg!(
        rows(&mut db, "SELECT v FROM m ORDER BY v"),
        vec![vec![i(2)], vec![i(3)], vec![i(4)]]
    );

    // TIME_BUCKET also works inside WHERE and with bound parameters.
    let got = db
        .execute_params(
            "SELECT COUNT(*) FROM m WHERE TIME_BUCKET(?, ts, 'ms') = TIME_BUCKET(?, ?, 'ms')",
            &[
                Value::Text("1d".into()),
                Value::Text("1d".into()),
                i(now_ms - 29 * day),
            ],
        )
        .unwrap();
    match &got[0] {
        QueryResult::Rows { rows, .. } => assert_dbg!(rows[0][0], i(1)),
        other => panic!("{:?}", other),
    }
    drop(db);
    cleanup(&p);
}

#[test]
fn check_constraint_with_time_bucket_roundtrips_and_now_is_rejected() {
    let p = temp_db("check");
    {
        let mut db = open_with_one(&p);
        db.execute("CREATE TABLE aligned (ts INTEGER, CHECK (TIME_BUCKET('1m', ts, 'ms') = ts))")
            .unwrap();
        db.execute("INSERT INTO aligned VALUES (120000)").unwrap();
        assert!(db.execute("INSERT INTO aligned VALUES (120001)").is_err());
        let e = err(&mut db, "CREATE TABLE bad (ts INTEGER, CHECK (ts < NOW()))");
        assert!(e.contains("NOW()"), "{}", e);
    }
    // The CHECK text persists through the catalog and still parses after reopen.
    let mut db = open_with_one(&p);
    assert!(db.execute("INSERT INTO aligned VALUES (59999)").is_err());
    db.execute("INSERT INTO aligned VALUES (180000)").unwrap();
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM aligned"), i(2));
    drop(db);
    cleanup(&p);
}

#[test]
fn plain_group_by_column_still_uses_vectorized_path() {
    let p = temp_db("vectorized");
    let mut db = open_with_one(&p);
    load_ticks(&mut db);
    let res = db
        .execute("EXPLAIN SELECT volume, COUNT(*) FROM ticks GROUP BY volume")
        .unwrap();
    let plan = match &res[0] {
        QueryResult::Message(s) => s.clone(),
        other => panic!("{:?}", other),
    };
    assert!(plan.to_ascii_uppercase().contains("VECTOR"), "{}", plan);
    drop(db);
    cleanup(&p);
}

#[test]
fn left_join_where_with_time_bucket_on_right_table() {
    let p = temp_db("left_join_tb");
    let mut db = open_with_one(&p);
    db.execute(
        "CREATE TABLE a (id INTEGER, x INTEGER);
         CREATE TABLE b (id INTEGER, ts INTEGER);
         INSERT INTO a VALUES (1, 60), (2, 120), (3, 0);
         INSERT INTO b VALUES (1, 75), (2, 190);",
    )
    .unwrap();

    // Predicate compares left column against TIME_BUCKET on right table column.
    let got = rows(
        &mut db,
        "SELECT a.id, b.ts
         FROM a LEFT JOIN b ON a.id = b.id
         WHERE a.x = TIME_BUCKET(60, b.ts)
         ORDER BY a.id",
    );
    assert_dbg!(got, vec![vec![i(1), i(75)]]);

    // OR conjunct references both left table and TIME_BUCKET on right table.
    let got = rows(
        &mut db,
        "SELECT a.id, b.ts
         FROM a LEFT JOIN b ON a.id = b.id
         WHERE a.id > 0 OR TIME_BUCKET(60, b.ts) = 0
         ORDER BY a.id",
    );
    assert_dbg!(
        got,
        vec![
            vec![i(1), i(75)],
            vec![i(2), i(190)],
            vec![i(3), Value::Null],
        ]
    );

    // Unmatched row where right-table TIME_BUCKET yields NULL must not fail pushdown.
    let got = rows(
        &mut db,
        "SELECT a.id, b.ts
         FROM a LEFT JOIN b ON a.id = b.id
         WHERE a.id = 3 OR TIME_BUCKET(60, b.ts) = 60
         ORDER BY a.id",
    );
    assert_dbg!(got, vec![vec![i(1), i(75)], vec![i(3), Value::Null]]);

    drop(db);
    cleanup(&p);
}

#[test]
fn group_by_alias_edge_cases() {
    let p = temp_db("group_by_alias_edges");
    let mut db = open_with_one(&p);
    db.execute(
        "CREATE TABLE a (id INTEGER, x INTEGER, ts INTEGER);
         CREATE TABLE b (id INTEGER, x INTEGER);
         CREATE TABLE empty_t (ts INTEGER, v INTEGER);
         INSERT INTO a VALUES (1, 10, 65), (2, 20, 125);
         INSERT INTO b VALUES (1, 100), (2, 200);",
    )
    .unwrap();

    // Duplicate SELECT alias referenced in GROUP BY must return an error.
    let e = err(
        &mut db,
        "SELECT TIME_BUCKET(60, ts) AS bkt, TIME_BUCKET(120, ts) AS bkt, COUNT(*)
         FROM a GROUP BY bkt",
    );
    assert!(e.to_ascii_lowercase().contains("ambiguous"), "{}", e);

    // Ambiguous real column across a JOIN must error even if a SELECT alias shares that name.
    let e = err(
        &mut db,
        "SELECT a.x AS x, COUNT(*)
         FROM a JOIN b ON a.id = b.id
         GROUP BY x",
    );
    assert!(e.to_ascii_lowercase().contains("ambiguous"), "{}", e);

    // Hidden rowid is not shadowed by a SELECT alias named rowid.
    let got = rows(
        &mut db,
        "SELECT x * 0 AS rowid, COUNT(*) FROM a GROUP BY rowid ORDER BY 1",
    );
    assert_dbg!(got, vec![vec![i(0), i(1)], vec![i(0), i(1)]]);

    // Aggregate via alias in GROUP BY fails even on an empty table.
    let e = err(&mut db, "SELECT COUNT(*) AS c FROM empty_t GROUP BY c");
    assert!(e.to_ascii_lowercase().contains("aggregate"), "{}", e);

    // Direct aggregate in GROUP BY also fails on an empty table.
    let e = err(&mut db, "SELECT ts FROM empty_t GROUP BY COUNT(*)");
    assert!(e.to_ascii_lowercase().contains("aggregate"), "{}", e);

    drop(db);
    cleanup(&p);
}

#[test]
fn now_is_consistent_within_a_single_statement() {
    let p = temp_db("now_consistency");
    let mut db = open_with_one(&p);
    db.execute("CREATE TABLE nums (n INTEGER)").unwrap();
    let mut sql = String::from("INSERT INTO nums VALUES ");
    for k in 0..200 {
        if k > 0 {
            sql.push_str(", ");
        }
        sql.push_str(&format!("({})", k));
    }
    db.execute(&sql).unwrap();

    // Two NOW('ns') calls in the same expression and across all rows must match.
    let got = rows(
        &mut db,
        "SELECT NOW('ns') = NOW('ns'), NOW('ns') FROM nums",
    );
    assert_eq!(got.len(), 200);
    let first_ts = got[0][1].clone();
    for row in &got {
        assert_dbg!(row[0], i(1));
        assert_dbg!(row[1], first_ts);
    }

    drop(db);
    cleanup(&p);
}

#[test]
fn check_constraints_ddl_api_nested_now_and_alter_table() {
    let p = temp_db("check_ddl_edges");
    {
        let mut db = open_with_one(&p);

        // Direct Rust DDL API create_table_full rejects NOW() in CHECK.
        let res = db.create_table_full(
            "api_bad",
            vec![ColumnDef {
                name: "ts".into(),
                col_type: ColumnType::Integer,
                primary_key: false,
                not_null: false,
                unique: false,
                default_value: None,
            }],
            Vec::new(),
            vec![CheckConstraint {
                name: None,
                expr_sql: "ts < NOW()".into(),
            }],
            Vec::new(),
        );
        let e = res.unwrap_err().to_string();
        assert!(e.contains("NOW()"), "{}", e);

        // Nested NOW() inside CHECK is rejected in both SQL and direct Rust DDL API.
        let e = err(
            &mut db,
            "CREATE TABLE nested_bad (ts INTEGER, CHECK (ts < TIME_BUCKET('1m', NOW())))",
        );
        assert!(e.contains("NOW()"), "{}", e);

        // ALTER TABLE ADD COLUMN ... CHECK rejects NOW() and accepts TIME_BUCKET.
        db.execute("CREATE TABLE events (id INTEGER)").unwrap();
        let e = err(
            &mut db,
            "ALTER TABLE events ADD COLUMN bad_ts INTEGER CHECK (bad_ts < NOW())",
        );
        assert!(e.contains("NOW()"), "{}", e);

        db.execute(
            "ALTER TABLE events ADD COLUMN ts INTEGER CHECK (TIME_BUCKET('1m', ts, 'ms') = ts)",
        )
        .unwrap();
        db.execute("INSERT INTO events VALUES (1, 120000)").unwrap();
        assert!(db.execute("INSERT INTO events VALUES (2, 120001)").is_err());

        // ALTER TABLE RENAME COLUMN rewrites the column inside TIME_BUCKET CHECK.
        db.execute("ALTER TABLE events RENAME COLUMN ts TO bucket_ts")
            .unwrap();
        db.execute("INSERT INTO events VALUES (3, 180000)").unwrap();
        assert!(db.execute("INSERT INTO events VALUES (4, 180001)").is_err());
    }

    // Reopen and verify the renamed TIME_BUCKET CHECK still enforces alignment.
    let mut db = open_with_one(&p);
    assert!(db.execute("INSERT INTO events VALUES (5, 240001)").is_err());
    db.execute("INSERT INTO events VALUES (6, 240000)").unwrap();
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM events"), i(3));

    drop(db);
    cleanup(&p);
}

#[test]
fn first_and_last_in_having_and_order_by() {
    let p = temp_db("first_last_having_order");
    let mut db = open_with_one(&p);
    load_ticks(&mut db);

    let got = rows(
        &mut db,
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS bucket,
                FIRST(price, ts) AS open,
                LAST(price, ts) AS close
         FROM ticks
         GROUP BY bucket
         HAVING LAST(price, ts) > FIRST(price, ts)
         ORDER BY LAST(price, ts) DESC",
    );
    assert_dbg!(
        got,
        vec![
            vec![i(120000), r(20.0), r(21.0)],
            vec![i(60000), r(10.0), r(11.0)],
        ]
    );

    let got = rows(
        &mut db,
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS bucket
         FROM ticks
         GROUP BY bucket
         ORDER BY FIRST(price, ts) DESC",
    );
    assert_dbg!(got, vec![vec![i(240000)], vec![i(120000)], vec![i(60000)]]);

    drop(db);
    cleanup(&p);
}

#[test]
fn insert_select_check_and_unique_failures_leave_table_unchanged() {
    let p = temp_db("insert_select_constraints");
    let mut db = open_with_one(&p);
    db.execute(
        "CREATE TABLE src (k INTEGER, v INTEGER);
         INSERT INTO src VALUES (1, 10), (2, -5);
         CREATE TABLE dst_check (k INTEGER, v INTEGER CHECK (v > 0));
         CREATE TABLE dst_uniq (k INTEGER UNIQUE, v INTEGER);
         INSERT INTO dst_uniq VALUES (1, 100);",
    )
    .unwrap();

    // CHECK failure on the second selected row aborts the whole INSERT ... SELECT.
    assert!(db
        .execute("INSERT INTO dst_check SELECT k, v FROM src")
        .is_err());
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM dst_check"), i(0));

    // UNIQUE failure against an existing row aborts the whole INSERT ... SELECT.
    assert!(db
        .execute("INSERT INTO dst_uniq SELECT k, v FROM src")
        .is_err());
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM dst_uniq"), i(1));

    // Duplicate key within the selected batch itself also aborts atomically.
    db.execute("CREATE TABLE dup_src (k INTEGER, v INTEGER); INSERT INTO dup_src VALUES (2, 20), (2, 30);")
        .unwrap();
    assert!(db
        .execute("INSERT INTO dst_uniq SELECT k, v FROM dup_src")
        .is_err());
    assert_dbg!(scalar(&mut db, "SELECT COUNT(*) FROM dst_uniq"), i(1));

    drop(db);
    cleanup(&p);
}
