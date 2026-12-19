//! Tests for vectorized GROUP BY on TIME_BUCKET, integer arithmetic expressions,
//! and vectorized FIRST/LAST aggregates (parity with the hash path and EXPLAIN plans).

use std::path::{Path, PathBuf};

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

macro_rules! assert_dbg {
    ($a:expr, $b:expr $(, $($arg:tt)+)?) => {
        assert_eq!(format!("{:?}", $a), format!("{:?}", $b) $(, $($arg)+)?)
    };
}

fn temp_db(name: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("squishdb_vec_tb_{}_{}.sqdb", name, std::process::id()));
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

fn open_small_pages(path: &Path) -> Database {
    let opts = DbOptions {
        page_rows: 64,
        ..DbOptions::default()
    };
    Database::open_with_options(path, opts).unwrap()
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let res = db.execute(sql).unwrap_or_else(|e| panic!("{}: {}", sql, e));
    for r in res.into_iter().rev() {
        if let QueryResult::Rows { rows, .. } = r {
            return rows;
        }
    }
    panic!("No rows for {}", sql);
}

fn explain(db: &mut Database, sql: &str) -> String {
    let q = format!("EXPLAIN {}", sql);
    let res = db.execute(&q).unwrap_or_else(|e| panic!("{}: {}", q, e));
    for r in res.into_iter().rev() {
        if let QueryResult::Message(s) = r {
            return s;
        }
    }
    panic!("No plan for {}", q);
}

fn assert_vectorized(db: &mut Database, sql: &str) {
    let plan = explain(db, sql);
    assert!(
        plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
        "expected vectorized plan for:\n  {}\ngot:\n  {}",
        sql,
        plan
    );
}

fn assert_hash_plan(db: &mut Database, sql: &str) {
    let plan = explain(db, sql);
    assert!(
        plan.contains("HASH AGGREGATE") && !plan.contains("VECTORIZED COLUMNAR SCAN"),
        "expected non-vectorized hash aggregate plan for:\n  {}\ngot:\n  {}",
        sql,
        plan
    );
}

/// Asserts that `vec_sql` runs on the vectorized path, `hash_sql` runs on the generic
/// hash aggregate path, and both return identical rows.
fn assert_parity(db: &mut Database, vec_sql: &str, hash_sql: &str) {
    assert_vectorized(db, vec_sql);
    assert_hash_plan(db, hash_sql);
    let vec_rows = rows(db, vec_sql);
    let hash_rows = rows(db, hash_sql);
    assert_dbg!(
        vec_rows,
        hash_rows,
        "vectorized vs hash mismatch:\n  vec:  {}\n  hash: {}",
        vec_sql,
        hash_sql
    );
}

fn populate_ticks(db: &mut Database, clustered: bool) {
    let ddl = if clustered {
        "CREATE TABLE ticks (id INTEGER, ts INTEGER, price REAL, volume INTEGER, note TEXT) CLUSTER BY (ts);"
    } else {
        "CREATE TABLE ticks (id INTEGER, ts INTEGER, price REAL, volume INTEGER, note TEXT);"
    };
    db.execute(ddl).unwrap();

    // Insert 700 rows across many 64-row pages so parallel workers (> 4 pages) execute,
    // plus leave tail rows in the hot buffer after checkpoint.
    let mut vals = Vec::new();
    let mut id = 1i64;

    // Pre-1970 negative timestamps, positive timestamps, tied timestamps within pages
    // and across page boundaries, NULL timestamps, and NULL prices at winning timestamps.
    for page in 0..10i64 {
        for slot in 0..64i64 {
            let global = page * 64 + slot;
            let (ts_sql, price_sql, vol, note_sql) = if global % 37 == 0 {
                ("NULL".to_string(), format!("{:.2}", 100.0 + (global as f64) * 0.25), (global % 17) + 1, format!("'null-ts-{}'", id))
            } else if slot == 0 || slot == 63 {
                // Force duplicate timestamps right across page boundaries!
                let boundary_ts = 120_000 + (page / 2) * 60_000;
                let price = if slot == 63 && page % 2 == 0 {
                    "NULL".to_string()
                } else {
                    format!("{:.2}", 50.0 + (global as f64) * 0.5)
                };
                (boundary_ts.to_string(), price, (global % 20) + 1, format!("'edge-{}'", id))
            } else if global < 128 {
                // Pre-1970 negative timestamps with ties and NULL winning values.
                let neg_ts = -180_000 + (global / 3) * 1_500;
                let price = if global % 9 == 0 {
                    "NULL".to_string()
                } else {
                    format!("{:.2}", 10.0 + ((global * 7) % 50) as f64)
                };
                (neg_ts.to_string(), price, (global % 10) + 1, format!("'neg-{}'", id))
            } else {
                // Mix unsorted or ascending timestamps depending on table mode, with duplicate ties.
                let base_ts = if clustered {
                    600_000 + (global / 2) * 1_000
                } else {
                    600_000 + (((global * 73) % 400) / 2) * 1_000
                };
                let price = if global % 19 == 0 {
                    "NULL".to_string()
                } else {
                    format!("{:.2}", 1000.0 + ((global * 13) % 200) as f64 * 0.25)
                };
                (base_ts.to_string(), price, (global % 25) + 1, format!("'row-{}'", id))
            };
            vals.push(format!("({}, {}, {}, {}, {})", id, ts_sql, price_sql, vol, note_sql));
            id += 1;
        }
    }
    db.execute(&format!("INSERT INTO ticks VALUES {};", vals.join(", ")))
        .unwrap();
    db.execute("CHECKPOINT;").unwrap();

    // Delete a subset of rows (including some page-boundary and NULL-ts rows) so deleted_slots
    // are exercised on flushed PAX pages.
    db.execute("DELETE FROM ticks WHERE id = 1 OR id = 64 OR id = 65 OR id = 128 OR id = 200;")
        .unwrap();

    // Append unflushed hot-buffer rows (not checkpointed!), including ties with flushed timestamps
    // and NULL values at winning timestamps.
    db.execute(
        "INSERT INTO ticks VALUES
            (9001, 120000, 999.5, 11, 'hot-tie-later'),
            (9002, -180000, NULL, 12, 'hot-neg-tie'),
            (9003, NULL, 77.0, 13, 'hot-null-ts'),
            (9004, 180000, 888.25, 14, 'hot-boundary'),
            (9005, 9999999, NULL, 15, 'hot-only-null-val');",
    )
    .unwrap();
}

#[test]
fn explain_uses_vectorized_plan_for_time_bucket_ohlc_and_arithmetic() {
    let p = temp_db("explain");
    let mut db = open_small_pages(&p);
    populate_ticks(&mut db, true);

    // OHLC with TIME_BUCKET alias + FIRST/MAX/MIN/LAST/SUM
    assert_vectorized(
        &mut db,
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS b,
                FIRST(price, ts), MAX(price), MIN(price), LAST(price, ts), SUM(volume)
         FROM ticks
         GROUP BY b
         ORDER BY b",
    );

    // TIME_BUCKET without alias
    assert_vectorized(
        &mut db,
        "SELECT TIME_BUCKET(60000, ts), COUNT(*), FIRST(price, ts), LAST(price, ts)
         FROM ticks
         GROUP BY TIME_BUCKET(60000, ts)
         ORDER BY TIME_BUCKET(60000, ts)",
    );

    // Arithmetic GROUP BY ts / 86400 (with and without alias)
    assert_vectorized(
        &mut db,
        "SELECT ts / 86400 AS day, COUNT(*), MAX(price)
         FROM ticks
         GROUP BY day
         ORDER BY day",
    );
    assert_vectorized(
        &mut db,
        "SELECT ts / 86400, COUNT(*), SUM(volume)
         FROM ticks
         GROUP BY ts / 86400
         ORDER BY ts / 86400",
    );

    // Other integer arithmetic operators
    assert_vectorized(
        &mut db,
        "SELECT ts + 100 AS shifted, COUNT(*) FROM ticks GROUP BY shifted ORDER BY shifted",
    );
    assert_vectorized(
        &mut db,
        "SELECT ts - 100 AS shifted, COUNT(*) FROM ticks GROUP BY shifted ORDER BY shifted",
    );
    assert_vectorized(
        &mut db,
        "SELECT ts * 2 AS doubled, COUNT(*) FROM ticks GROUP BY doubled ORDER BY doubled",
    );

    // Global FIRST / LAST without GROUP BY
    assert_vectorized(
        &mut db,
        "SELECT FIRST(price, ts), LAST(price, ts), MIN(price), MAX(price) FROM ticks",
    );

    // Multi-column GROUP BY combining plain column and TIME_BUCKET
    assert_vectorized(
        &mut db,
        "SELECT volume, TIME_BUCKET('1m', ts, 'ms') AS b, FIRST(price, ts), LAST(price, ts)
         FROM ticks
         GROUP BY volume, b
         ORDER BY volume, b",
    );

    // Control query with non-vectorizable OR predicate must use the generic hash path.
    assert_hash_plan(
        &mut db,
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS b, FIRST(price, ts), LAST(price, ts)
         FROM ticks
         WHERE 1 = 1 OR 0 = 1
         GROUP BY b
         ORDER BY b",
    );

    drop(db);
    cleanup(&p);
}

#[test]
fn parity_time_bucket_ohlc_clustered_and_unclustered_multipage() {
    for clustered in [true, false] {
        let name = if clustered {
            "parity_ohlc_clustered"
        } else {
            "parity_ohlc_unclustered"
        };
        let p = temp_db(name);
        let mut db = open_small_pages(&p);
        populate_ticks(&mut db, clustered);

        // Full OHLC with alias GROUP BY, negative + NULL timestamps, ties across pages & hot buffer.
        assert_parity(
            &mut db,
            "SELECT TIME_BUCKET('1m', ts, 'ms') AS b,
                    FIRST(price, ts) AS open,
                    MAX(price) AS high,
                    MIN(price) AS low,
                    LAST(price, ts) AS close,
                    SUM(volume) AS vol,
                    AVG(volume) AS avg_vol,
                    COUNT(price) AS non_null_prices,
                    COUNT(*) AS n
             FROM ticks
             GROUP BY b
             ORDER BY b",
            "SELECT TIME_BUCKET('1m', ts, 'ms') AS b,
                    FIRST(price, ts) AS open,
                    MAX(price) AS high,
                    MIN(price) AS low,
                    LAST(price, ts) AS close,
                    SUM(volume) AS vol,
                    AVG(volume) AS avg_vol,
                    COUNT(price) AS non_null_prices,
                    COUNT(*) AS n
             FROM ticks
             WHERE 1 = 1 OR 0 = 1
             GROUP BY b
             ORDER BY b",
        );

        // With vectorizable WHERE filter + HAVING + DESC ordering + LIMIT/OFFSET.
        assert_parity(
            &mut db,
            "SELECT TIME_BUCKET(60000, ts) AS b,
                    FIRST(note, ts) AS first_note,
                    LAST(note, ts) AS last_note,
                    COUNT(*) AS n
             FROM ticks
             WHERE volume >= 5
             GROUP BY TIME_BUCKET(60000, ts)
             HAVING n >= 2
             ORDER BY b DESC
             LIMIT 10 OFFSET 1",
            "SELECT TIME_BUCKET(60000, ts) AS b,
                    FIRST(note, ts) AS first_note,
                    LAST(note, ts) AS last_note,
                    COUNT(*) AS n
             FROM ticks
             WHERE volume >= 5 AND (1 = 1 OR 0 = 1)
             GROUP BY TIME_BUCKET(60000, ts)
             HAVING n >= 2
             ORDER BY b DESC
             LIMIT 10 OFFSET 1",
        );

        // Global FIRST/LAST (no GROUP BY).
        assert_parity(
            &mut db,
            "SELECT FIRST(price, ts), LAST(price, ts), FIRST(note, ts), LAST(note, ts), COUNT(*)
             FROM ticks",
            "SELECT FIRST(price, ts), LAST(price, ts), FIRST(note, ts), LAST(note, ts), COUNT(*)
             FROM ticks
             WHERE 1 = 1 OR 0 = 1",
        );

        // Subquery grouping only on TIME_BUCKET (0 aggregates).
        assert_parity(
            &mut db,
            "SELECT TIME_BUCKET('1m', ts, 'ms') AS b FROM ticks GROUP BY b ORDER BY b",
            "SELECT TIME_BUCKET('1m', ts, 'ms') AS b FROM ticks WHERE 1 = 1 OR 0 = 1 GROUP BY b ORDER BY b",
        );

        drop(db);
        cleanup(&p);
    }
}

#[test]
fn parity_arithmetic_group_by_keys() {
    let p = temp_db("parity_arith");
    let mut db = open_small_pages(&p);
    populate_ticks(&mut db, false);

    // ts / 86400 (positive, negative, zero, NULLs, multi-page + hot buffer + deletions)
    assert_parity(
        &mut db,
        "SELECT ts / 86400 AS day, COUNT(*), FIRST(price, ts), LAST(price, ts), SUM(volume)
         FROM ticks
         GROUP BY day
         ORDER BY day",
        "SELECT ts / 86400 AS day, COUNT(*), FIRST(price, ts), LAST(price, ts), SUM(volume)
         FROM ticks
         WHERE 1 = 1 OR 0 = 1
         GROUP BY day
         ORDER BY day",
    );

    // Negative divisor
    assert_parity(
        &mut db,
        "SELECT ts / -60000 AS neg_b, COUNT(*), SUM(volume)
         FROM ticks
         GROUP BY ts / -60000
         ORDER BY ts / -60000",
        "SELECT ts / -60000 AS neg_b, COUNT(*), SUM(volume)
         FROM ticks
         WHERE 1 = 1 OR 0 = 1
         GROUP BY ts / -60000
         ORDER BY ts / -60000",
    );

    // Add, Sub, Mul (including commutative literal on the left)
    assert_parity(
        &mut db,
        "SELECT volume + 10 AS k, COUNT(*), MAX(price) FROM ticks GROUP BY k ORDER BY k",
        "SELECT volume + 10 AS k, COUNT(*), MAX(price) FROM ticks WHERE 1 = 1 OR 0 = 1 GROUP BY k ORDER BY k",
    );
    assert_parity(
        &mut db,
        "SELECT 10 + volume AS k, COUNT(*), MAX(price) FROM ticks GROUP BY volume + 10 ORDER BY k",
        "SELECT 10 + volume AS k, COUNT(*), MAX(price) FROM ticks WHERE 1 = 1 OR 0 = 1 GROUP BY volume + 10 ORDER BY k",
    );
    assert_parity(
        &mut db,
        "SELECT volume - 5 AS k, COUNT(*), MIN(price) FROM ticks GROUP BY k ORDER BY k",
        "SELECT volume - 5 AS k, COUNT(*), MIN(price) FROM ticks WHERE 1 = 1 OR 0 = 1 GROUP BY k ORDER BY k",
    );
    assert_parity(
        &mut db,
        "SELECT volume * 3 AS k, COUNT(*), SUM(volume) FROM ticks GROUP BY 3 * volume ORDER BY k",
        "SELECT volume * 3 AS k, COUNT(*), SUM(volume) FROM ticks WHERE 1 = 1 OR 0 = 1 GROUP BY 3 * volume ORDER BY k",
    );

    // Division by zero falls back cleanly and puts all rows into NULL group.
    let div0_rows = rows(
        &mut db,
        "SELECT ts / 0 AS z, COUNT(*) FROM ticks GROUP BY z",
    );
    let total = rows(&mut db, "SELECT COUNT(*) FROM ticks")[0][0].clone();
    assert_dbg!(div0_rows, vec![vec![Value::Null, total]]);

    drop(db);
    cleanup(&p);
}

#[test]
fn parity_first_last_all_value_and_timestamp_types() {
    let p = temp_db("parity_first_last_types");
    let mut db = open_small_pages(&p);
    db.execute(
        "CREATE TABLE mixed (
            grp TEXT,
            ts_int INTEGER,
            ts_real REAL,
            ts_txt TEXT,
            v_int INTEGER,
            v_real REAL,
            v_txt TEXT,
            v_blob BLOB
        );",
    )
    .unwrap();

    // 400 rows across >6 pages so parallel workers run, plus ties across pages and NULLs.
    let mut vals = Vec::new();
    for k in 0..400i64 {
        let grp = match k % 5 {
            0 => "'A'",
            1 => "'B'",
            2 => "'C'",
            3 => "'D'",
            _ => "NULL",
        };
        let ts_int = if k % 11 == 0 {
            "NULL".to_string()
        } else {
            ((k % 23) * 10).to_string()
        };
        let ts_real = if k % 13 == 0 {
            "NULL".to_string()
        } else {
            format!("{:.1}", (k % 19) as f64 * 0.5)
        };
        let ts_txt = if k % 17 == 0 {
            "NULL".to_string()
        } else {
            format!("'t{:02}'", k % 15)
        };
        let v_int = if k % 7 == 0 { "NULL".to_string() } else { k.to_string() };
        let v_real = if k % 9 == 0 {
            "NULL".to_string()
        } else {
            format!("{:.2}", k as f64 + 0.25)
        };
        let v_txt = if k % 6 == 0 {
            "NULL".to_string()
        } else {
            format!("'v{}'", k)
        };
        let v_blob = if k % 8 == 0 {
            "NULL".to_string()
        } else {
            format!("'blob_{}'", k)
        };
        vals.push(format!(
            "({}, {}, {}, {}, {}, {}, {}, {})",
            grp, ts_int, ts_real, ts_txt, v_int, v_real, v_txt, v_blob
        ));
    }
    db.execute(&format!("INSERT INTO mixed VALUES {};", vals.join(", ")))
        .unwrap();
    db.execute("CHECKPOINT;").unwrap();
    // Unflushed hot-buffer rows with tied timestamps.
    db.execute(
        "INSERT INTO mixed VALUES
            ('A', 0, 0.0, 't00', 9999, 99.5, 'hot_a', 'hot_ba'),
            ('B', 220, 9.0, 't14', NULL, NULL, NULL, NULL),
            (NULL, 0, 0.0, 't00', 8888, 88.5, 'hot_null', 'hot_bn');",
    )
    .unwrap();

    // Test FIRST/LAST over INTEGER, REAL, TEXT, BLOB values ordered by INTEGER, REAL, and TEXT ts.
    assert_parity(
        &mut db,
        "SELECT grp,
                FIRST(v_int, ts_int), LAST(v_int, ts_int),
                FIRST(v_real, ts_real), LAST(v_real, ts_real),
                FIRST(v_txt, ts_txt), LAST(v_txt, ts_txt),
                FIRST(v_blob, ts_int), LAST(v_blob, ts_int)
         FROM mixed
         GROUP BY grp
         ORDER BY grp",
        "SELECT grp,
                FIRST(v_int, ts_int), LAST(v_int, ts_int),
                FIRST(v_real, ts_real), LAST(v_real, ts_real),
                FIRST(v_txt, ts_txt), LAST(v_txt, ts_txt),
                FIRST(v_blob, ts_int), LAST(v_blob, ts_int)
         FROM mixed
         WHERE 1 = 1 OR 0 = 1
         GROUP BY grp
         ORDER BY grp",
    );

    drop(db);
    cleanup(&p);
}

#[test]
fn time_bucket_i64_min_underflow_and_overflow_match_hash_path() {
    let p = temp_db("i64_min_underflow");
    let mut db = open_small_pages(&p);
    db.execute("CREATE TABLE extreme (id INTEGER, ts INTEGER, v INTEGER);")
        .unwrap();

    // Put normal rows across multiple pages plus i64::MIN in a later page.
    let mut vals = Vec::new();
    for id in 1..=320i64 {
        let ts = if id == 300 {
            i64::MIN
        } else {
            id * 1000
        };
        vals.push(format!("({}, {}, {})", id, ts, id));
    }
    db.execute(&format!("INSERT INTO extreme VALUES {};", vals.join(", ")))
        .unwrap();
    db.execute("CHECKPOINT;").unwrap();

    // i64::MIN with width 1000 must fail with the exact same error on vectorized and hash paths.
    let vec_err = db
        .execute("SELECT TIME_BUCKET(1000, ts) AS b, COUNT(*) FROM extreme GROUP BY b")
        .unwrap_err()
        .to_string();
    let hash_err = db
        .execute(
            "SELECT TIME_BUCKET(1000, ts) AS b, COUNT(*) FROM extreme WHERE 1 = 1 OR 0 = 1 GROUP BY b",
        )
        .unwrap_err()
        .to_string();
    assert_eq!(vec_err, hash_err);
    assert!(vec_err.contains("out of range"), "{}", vec_err);

    // i64::MIN with width 1024 divides evenly and succeeds on both paths.
    assert_parity(
        &mut db,
        "SELECT TIME_BUCKET(1024, ts) AS b, COUNT(*) FROM extreme GROUP BY b ORDER BY b LIMIT 5",
        "SELECT TIME_BUCKET(1024, ts) AS b, COUNT(*) FROM extreme WHERE 1 = 1 OR 0 = 1 GROUP BY b ORDER BY b LIMIT 5",
    );

    // i64::MIN / -1 overflows identically on vectorized and hash paths.
    let div_vec_err = db
        .execute("SELECT ts / -1 AS d, COUNT(*) FROM extreme GROUP BY d")
        .unwrap_err()
        .to_string();
    let div_hash_err = db
        .execute("SELECT ts / -1 AS d, COUNT(*) FROM extreme WHERE 1 = 1 OR 0 = 1 GROUP BY d")
        .unwrap_err()
        .to_string();
    assert_eq!(div_vec_err, div_hash_err);
    assert!(div_vec_err.contains("overflow"), "{}", div_vec_err);

    // When WHERE excludes the i64::MIN row, both TIME_BUCKET(1000, ts) and ts / -1 succeed!
    assert_parity(
        &mut db,
        "SELECT TIME_BUCKET(1000, ts) AS b, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY b ORDER BY b LIMIT 5",
        "SELECT TIME_BUCKET(1000, ts) AS b, COUNT(*) FROM extreme WHERE ts > 0 AND (1 = 1 OR 0 = 1) GROUP BY b ORDER BY b LIMIT 5",
    );
    assert_parity(
        &mut db,
        "SELECT ts / -1 AS d, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY d ORDER BY d LIMIT 5",
        "SELECT ts / -1 AS d, COUNT(*) FROM extreme WHERE ts > 0 AND (1 = 1 OR 0 = 1) GROUP BY d ORDER BY d LIMIT 5",
    );

    // Invalid width/unit and NULL width match hash path behavior cleanly.
    for bad_q in [
        "SELECT TIME_BUCKET(0, ts) AS b, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY b",
        "SELECT TIME_BUCKET(-60, ts) AS b, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY b",
        "SELECT TIME_BUCKET('1 month', ts) AS b, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY b",
        "SELECT TIME_BUCKET('500ms', ts, 's') AS b, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY b",
    ] {
        assert!(db.execute(bad_q).is_err(), "expected error for {}", bad_q);
    }
    let null_w = rows(
        &mut db,
        "SELECT TIME_BUCKET(NULL, ts) AS b, COUNT(*) FROM extreme WHERE ts > 0 GROUP BY b",
    );
    assert_dbg!(null_w, vec![vec![Value::Null, Value::Integer(319)]]);

    // Deleting the i64::MIN row means TIME_BUCKET(1000, ts) over the whole table now succeeds.
    db.execute("DELETE FROM extreme WHERE id = 300;").unwrap();
    assert_parity(
        &mut db,
        "SELECT TIME_BUCKET(1000, ts) AS b, COUNT(*) FROM extreme GROUP BY b ORDER BY b LIMIT 5",
        "SELECT TIME_BUCKET(1000, ts) AS b, COUNT(*) FROM extreme WHERE 1 = 1 OR 0 = 1 GROUP BY b ORDER BY b LIMIT 5",
    );

    drop(db);
    cleanup(&p);
}

#[test]
fn parity_multicolumn_group_by_with_time_bucket_and_first_last() {
    let p = temp_db("parity_multicolumn_tb");
    let mut db = open_small_pages(&p);
    db.execute("CREATE TABLE quotes (sym TEXT, ts INTEGER, price REAL, qty INTEGER);")
        .unwrap();

    let mut vals = Vec::new();
    for k in 0..420i64 {
        let sym = match k % 4 {
            0 => "'AAPL'",
            1 => "'MSFT'",
            2 => "'GOOG'",
            _ => "NULL",
        };
        let ts = if k % 29 == 0 {
            "NULL".to_string()
        } else {
            (1_000_000 + (k / 3) * 15_000).to_string()
        };
        let price = if k % 17 == 0 {
            "NULL".to_string()
        } else {
            format!("{:.2}", 100.0 + (k % 50) as f64)
        };
        vals.push(format!("({}, {}, {}, {})", sym, ts, price, (k % 10) + 1));
    }
    db.execute(&format!("INSERT INTO quotes VALUES {};", vals.join(", ")))
        .unwrap();
    db.execute("CHECKPOINT;").unwrap();
    db.execute("DELETE FROM quotes WHERE qty = 3;").unwrap();
    db.execute(
        "INSERT INTO quotes VALUES
            ('AAPL', 1000000, 777.0, 5),
            (NULL, NULL, 12.0, 2);",
    )
    .unwrap();

    assert_parity(
        &mut db,
        "SELECT sym, TIME_BUCKET('1m', ts, 'ms') AS b,
                FIRST(price, ts) AS open, LAST(price, ts) AS close,
                SUM(qty) AS total_qty, COUNT(*) AS n
         FROM quotes
         GROUP BY sym, b
         ORDER BY sym, b",
        "SELECT sym, TIME_BUCKET('1m', ts, 'ms') AS b,
                FIRST(price, ts) AS open, LAST(price, ts) AS close,
                SUM(qty) AS total_qty, COUNT(*) AS n
         FROM quotes
         WHERE 1 = 1 OR 0 = 1
         GROUP BY sym, b
         ORDER BY sym, b",
    );

    drop(db);
    cleanup(&p);
}

#[test]
fn parity_alter_add_column_missing_on_older_pages() {
    let p = temp_db("parity_alter_add_col");
    let mut db = open_small_pages(&p);
    db.execute("CREATE TABLE events (id INTEGER);").unwrap();

    // Flush 3 pages before adding `ts` and `val` columns.
    let mut vals = Vec::new();
    for id in 1..=200i64 {
        vals.push(format!("({})", id));
    }
    db.execute(&format!("INSERT INTO events VALUES {};", vals.join(", ")))
        .unwrap();
    db.execute("CHECKPOINT;").unwrap();

    db.execute("ALTER TABLE events ADD COLUMN ts INTEGER;")
        .unwrap();
    db.execute("ALTER TABLE events ADD COLUMN val REAL;")
        .unwrap();

    // Flush 3 more pages with real `ts` and `val` values, plus ties.
    let mut vals2 = Vec::new();
    for k in 0..200i64 {
        let ts = 60_000 + (k / 4) * 15_000;
        let v = 10.0 + (k as f64) * 0.5;
        vals2.push(format!("({}, {}, {:.2})", 201 + k, ts, v));
    }
    db.execute(&format!("INSERT INTO events VALUES {};", vals2.join(", ")))
        .unwrap();
    db.execute("CHECKPOINT;").unwrap();

    assert_parity(
        &mut db,
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS b,
                FIRST(val, ts), LAST(val, ts), COUNT(*)
         FROM events
         GROUP BY b
         ORDER BY b",
        "SELECT TIME_BUCKET('1m', ts, 'ms') AS b,
                FIRST(val, ts), LAST(val, ts), COUNT(*)
         FROM events
         WHERE 1 = 1 OR 0 = 1
         GROUP BY b
         ORDER BY b",
    );

    assert_parity(
        &mut db,
        "SELECT ts / 60000 AS m, FIRST(val, ts), LAST(val, ts), COUNT(*)
         FROM events
         GROUP BY m
         ORDER BY m",
        "SELECT ts / 60000 AS m, FIRST(val, ts), LAST(val, ts), COUNT(*)
         FROM events
         WHERE 1 = 1 OR 0 = 1
         GROUP BY m
         ORDER BY m",
    );

    drop(db);
    cleanup(&p);
}
