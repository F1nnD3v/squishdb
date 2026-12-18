use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn tmp_path(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "squishdb_vec_between_{}_{}_{}.sqdb",
        name,
        std::process::id(),
        n
    ));
    cleanup(&p);
    p
}

fn cleanup(p: &PathBuf) {
    let _ = std::fs::remove_file(p);
    for suffix in ["-wal", ".lock", "-mvcc.log", "-mvcc.meta", "-mvcc.snap.lock"] {
        let mut s = p.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn query_rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let mut results = db
        .execute(sql)
        .unwrap_or_else(|e| panic!("SQL failed: {sql}\n{e}"));
    match results.pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("Expected rows for `{sql}`, got {:?}", other),
    }
}

fn explain_plan(db: &mut Database, sql: &str) -> String {
    let mut results = db
        .execute(&format!("EXPLAIN {sql}"))
        .unwrap_or_else(|e| panic!("EXPLAIN failed: {sql}\n{e}"));
    match results.pop() {
        Some(QueryResult::Message(m)) => m,
        other => panic!("Expected EXPLAIN message for `{sql}`, got {:?}", other),
    }
}

fn assert_rows_eq(actual: &[Vec<Value>], expected: &[Vec<Value>], ctx: &str) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "{ctx}: row count mismatch: actual={actual:?}, expected={expected:?}"
    );
    for (ri, (ar, er)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            ar.len(),
            er.len(),
            "{ctx}: col count mismatch at row {ri}: actual={ar:?}, expected={er:?}"
        );
        for (ci, (av, ev)) in ar.iter().zip(er.iter()).enumerate() {
            assert!(
                av.exact_eq(ev),
                "{ctx}: mismatch at row {ri} col {ci}: actual={av:?}, expected={ev:?}"
            );
        }
    }
}

#[test]
fn between_integer_real_text_matches_ge_and_le() {
    let path = tmp_path("int_real_text");
    let opts = DbOptions {
        page_rows: 32,
        parallel_workers: 2,
        ..Default::default()
    };
    let mut db = Database::open_with_options(&path, opts).unwrap();

    db.execute(
        "CREATE TABLE items (id INTEGER, i INTEGER, r REAL, t_dict TEXT, t_raw TEXT, grp TEXT);",
    )
    .unwrap();

    // Populate flushed PAX pages with negative values, exact bounds, -0.0, NULLs,
    // low-cardinality text (DictText), and high-cardinality unique text (RawSplit).
    let dict_vals = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];
    let mut rows: Vec<Vec<Value>> = Vec::new();
    for idx in 0..160i64 {
        let i_val = if idx % 17 == 0 {
            Value::Null
        } else {
            Value::Integer(idx - 50)
        };
        let r_val = if idx % 19 == 0 {
            Value::Null
        } else if idx == 50 {
            Value::Real(-0.0)
        } else {
            Value::Real((idx - 50) as f64 * 0.5)
        };
        let td_val = if idx % 23 == 0 {
            Value::Null
        } else {
            Value::Text(dict_vals[(idx as usize) % dict_vals.len()].to_string())
        };
        let tr_val = if idx % 29 == 0 {
            Value::Null
        } else {
            Value::Text(format!("k{:04}", idx))
        };
        let grp_val = Value::Text(format!("g{}", idx % 4));
        rows.push(vec![Value::Integer(idx), i_val, r_val, td_val, tr_val, grp_val]);
    }
    db.insert_batch("items", rows).unwrap();
    db.checkpoint().unwrap();

    // Delete a few rows inside the target ranges so deleted_slots interaction is tested.
    db.execute("DELETE FROM items WHERE id IN (45, 60, 75);").unwrap();

    // Keep additional rows unflushed in the hot buffer (exercises ColumnVector::Text too).
    db.insert_batch(
        "items",
        vec![
            vec![
                Value::Integer(1000),
                Value::Integer(10),
                Value::Real(5.0),
                Value::Text("charlie".into()),
                Value::Text("k0060".into()),
                Value::Text("g1".into()),
            ],
            vec![
                Value::Integer(1001),
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Null,
                Value::Text("g2".into()),
            ],
        ],
    )
    .unwrap();

    let pairs = [
        // Integer bounds (negative to positive, exact boundaries)
        ("i BETWEEN -10 AND 10", "i >= -10 AND i <= 10"),
        ("i BETWEEN -50 AND -45", "i >= -50 AND i <= -45"),
        // Real bounds (including 0.0 matching -0.0 and fractional bounds)
        ("r BETWEEN -5.0 AND 5.0", "r >= -5.0 AND r <= 5.0"),
        ("r BETWEEN 0.0 AND 10.5", "r >= 0.0 AND r <= 10.5"),
        // DictText bounds
        (
            "t_dict BETWEEN 'bravo' AND 'delta'",
            "t_dict >= 'bravo' AND t_dict <= 'delta'",
        ),
        // High-cardinality RawSplit / hot-buffer Text bounds
        (
            "t_raw BETWEEN 'k0040' AND 'k0080'",
            "t_raw >= 'k0040' AND t_raw <= 'k0080'",
        ),
        // Compound AND combining multiple BETWEEN clauses
        (
            "i BETWEEN -10 AND 40 AND t_dict BETWEEN 'bravo' AND 'echo'",
            "i >= -10 AND i <= 40 AND t_dict >= 'bravo' AND t_dict <= 'echo'",
        ),
    ];

    for (between_pred, range_pred) in pairs {
        // Plain row scan equivalence
        let r_b = query_rows(
            &mut db,
            &format!("SELECT id, i, r, t_dict, t_raw FROM items WHERE {between_pred} ORDER BY id;"),
        );
        let r_g = query_rows(
            &mut db,
            &format!("SELECT id, i, r, t_dict, t_raw FROM items WHERE {range_pred} ORDER BY id;"),
        );
        assert!(!r_b.is_empty(), "expected matching rows for `{between_pred}`");
        assert_rows_eq(&r_b, &r_g, &format!("plain scan `{between_pred}`"));

        // Global aggregate equivalence + vectorized EXPLAIN verification
        let agg_b_sql = format!(
            "SELECT COUNT(*), COUNT(i), AVG(i), MIN(i), MAX(i), MIN(r), MAX(r) FROM items WHERE {between_pred};"
        );
        let agg_g_sql = format!(
            "SELECT COUNT(*), COUNT(i), AVG(i), MIN(i), MAX(i), MIN(r), MAX(r) FROM items WHERE {range_pred};"
        );
        let a_b = query_rows(&mut db, &agg_b_sql);
        let a_g = query_rows(&mut db, &agg_g_sql);
        assert_rows_eq(&a_b, &a_g, &format!("global agg `{between_pred}`"));

        let plan = explain_plan(&mut db, &agg_b_sql);
        assert!(
            plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
            "expected vectorized plan for `{agg_b_sql}`, got:\n{plan}"
        );

        // GROUP BY aggregate equivalence + vectorized EXPLAIN verification
        let gb_b_sql = format!(
            "SELECT grp, COUNT(*), SUM(i), MIN(t_dict), MAX(t_raw) FROM items WHERE {between_pred} GROUP BY grp ORDER BY grp;"
        );
        let gb_g_sql = format!(
            "SELECT grp, COUNT(*), SUM(i), MIN(t_dict), MAX(t_raw) FROM items WHERE {range_pred} GROUP BY grp ORDER BY grp;"
        );
        let g_b = query_rows(&mut db, &gb_b_sql);
        let g_g = query_rows(&mut db, &gb_g_sql);
        assert_rows_eq(&g_b, &g_g, &format!("group by `{between_pred}`"));

        let gb_plan = explain_plan(&mut db, &gb_b_sql);
        assert!(
            gb_plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
            "expected vectorized GROUP BY plan for `{gb_b_sql}`, got:\n{gb_plan}"
        );
    }

    // Qualified column with table alias works on vectorized path; wrong qualifier errors.
    let alias_sql = "SELECT COUNT(*) FROM items AS a WHERE a.i BETWEEN -10 AND 10;";
    let alias_plan = explain_plan(&mut db, alias_sql);
    assert!(
        alias_plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
        "expected vectorized plan for aliased BETWEEN, got:\n{alias_plan}"
    );
    let alias_cnt = query_rows(&mut db, alias_sql);
    let plain_cnt = query_rows(
        &mut db,
        "SELECT COUNT(*) FROM items WHERE i >= -10 AND i <= 10;",
    );
    assert_rows_eq(&alias_cnt, &plain_cnt, "aliased BETWEEN");
    assert!(
        db.execute("SELECT COUNT(*) FROM items AS a WHERE wrong.i BETWEEN -10 AND 10;")
            .is_err(),
        "wrong table qualifier must error"
    );

    // Empty table behavior
    db.execute("CREATE TABLE empty_t (i INTEGER, r REAL, t TEXT, grp TEXT);")
        .unwrap();
    assert!(query_rows(&mut db, "SELECT * FROM empty_t WHERE i BETWEEN 1 AND 10;").is_empty());
    let empty_agg = query_rows(
        &mut db,
        "SELECT COUNT(*), MIN(i), MAX(i) FROM empty_t WHERE i BETWEEN 1 AND 10;",
    );
    assert_rows_eq(
        &empty_agg,
        &[vec![Value::Integer(0), Value::Null, Value::Null]],
        "empty table global agg",
    );
    assert!(query_rows(
        &mut db,
        "SELECT grp, COUNT(*) FROM empty_t WHERE t BETWEEN 'a' AND 'z' GROUP BY grp;"
    )
    .is_empty());

    drop(db);
    cleanup(&path);
}

#[test]
fn between_inverted_bounds_returns_empty() {
    let path = tmp_path("inverted");
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE t (i INTEGER, r REAL, s TEXT, grp TEXT);")
        .unwrap();
    db.execute(
        "INSERT INTO t VALUES (1, 1.5, 'a', 'g1'), (5, 5.5, 'm', 'g1'), (10, 10.5, 'z', 'g2'), (NULL, NULL, NULL, 'g2');",
    )
    .unwrap();
    db.checkpoint().unwrap();

    for (pred, label) in [
        ("i BETWEEN 10 AND 1", "int"),
        ("r BETWEEN 10.5 AND 1.5", "real"),
        ("s BETWEEN 'z' AND 'a'", "text"),
    ] {
        let rows = query_rows(&mut db, &format!("SELECT * FROM t WHERE {pred};"));
        assert!(rows.is_empty(), "{label}: expected 0 rows for `{pred}`");

        let agg_sql = format!("SELECT COUNT(*), MIN(i), MAX(i) FROM t WHERE {pred};");
        let agg = query_rows(&mut db, &agg_sql);
        assert_rows_eq(
            &agg,
            &[vec![Value::Integer(0), Value::Null, Value::Null]],
            &format!("{label} global agg"),
        );
        let plan = explain_plan(&mut db, &agg_sql);
        assert!(
            plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
            "{label}: expected vectorized plan for `{agg_sql}`, got:\n{plan}"
        );

        let gb = query_rows(
            &mut db,
            &format!("SELECT grp, COUNT(*) FROM t WHERE {pred} GROUP BY grp;"),
        );
        assert!(gb.is_empty(), "{label}: expected 0 groups for `{pred}`");
    }

    drop(db);
    cleanup(&path);
}

#[test]
fn between_null_bounds_not_between_and_three_valued_logic() {
    let path = tmp_path("null_3vl");
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE t (x INTEGER);").unwrap();
    db.execute("INSERT INTO t VALUES (1), (5), (10), (15), (20), (NULL);")
        .unwrap();
    db.checkpoint().unwrap();

    // NULL bounds in WHERE match 0 rows (both plain scan and aggregate).
    for pred in [
        "x BETWEEN NULL AND 10",
        "x BETWEEN 5 AND NULL",
        "x BETWEEN NULL AND NULL",
    ] {
        assert!(
            query_rows(&mut db, &format!("SELECT x FROM t WHERE {pred};")).is_empty(),
            "expected 0 rows for `{pred}`"
        );
        let cnt = query_rows(&mut db, &format!("SELECT COUNT(*) FROM t WHERE {pred};"));
        assert_rows_eq(&cnt, &[vec![Value::Integer(0)]], pred);
    }

    // Combined with OR: NULL/FALSE OR TRUE => TRUE.
    let or1 = query_rows(
        &mut db,
        "SELECT x FROM t WHERE (x BETWEEN NULL AND 10) OR x = 20 ORDER BY x;",
    );
    assert_rows_eq(&or1, &[vec![Value::Integer(20)]], "OR with low=NULL");

    let or2 = query_rows(
        &mut db,
        "SELECT x FROM t WHERE (x BETWEEN 10 AND NULL) OR x = 20 ORDER BY x;",
    );
    assert_rows_eq(&or2, &[vec![Value::Integer(20)]], "OR with high=NULL");

    // Combined with NOT:
    // x BETWEEN 10 AND NULL is FALSE when x < 10, NULL when x >= 10 or x IS NULL.
    // So NOT (x BETWEEN 10 AND NULL) is TRUE only for x < 10 -> {1, 5}.
    let not1 = query_rows(
        &mut db,
        "SELECT x FROM t WHERE NOT (x BETWEEN 10 AND NULL) ORDER BY x;",
    );
    assert_rows_eq(
        &not1,
        &[vec![Value::Integer(1)], vec![Value::Integer(5)]],
        "NOT (x BETWEEN 10 AND NULL)",
    );
    let not1_cnt = query_rows(
        &mut db,
        "SELECT COUNT(*) FROM t WHERE NOT (x BETWEEN 10 AND NULL);",
    );
    assert_rows_eq(&not1_cnt, &[vec![Value::Integer(2)]], "COUNT NOT high=NULL");

    // x BETWEEN NULL AND 10 is FALSE when x > 10, NULL when x <= 10 or x IS NULL.
    // So NOT (x BETWEEN NULL AND 10) is TRUE only for x > 10 -> {15, 20}.
    let not2 = query_rows(
        &mut db,
        "SELECT x FROM t WHERE NOT (x BETWEEN NULL AND 10) ORDER BY x;",
    );
    assert_rows_eq(
        &not2,
        &[vec![Value::Integer(15)], vec![Value::Integer(20)]],
        "NOT (x BETWEEN NULL AND 10)",
    );

    // NOT (x BETWEEN NULL AND NULL) is always NULL -> 0 rows.
    assert!(
        query_rows(&mut db, "SELECT x FROM t WHERE NOT (x BETWEEN NULL AND NULL);").is_empty()
    );

    // NOT BETWEEN returns exact complement excluding NULLs.
    let nb = query_rows(
        &mut db,
        "SELECT x FROM t WHERE x NOT BETWEEN 5 AND 15 ORDER BY x;",
    );
    assert_rows_eq(
        &nb,
        &[vec![Value::Integer(1)], vec![Value::Integer(20)]],
        "NOT BETWEEN 5 AND 15",
    );
    let nb_cnt = query_rows(
        &mut db,
        "SELECT COUNT(*) FROM t WHERE x NOT BETWEEN 5 AND 15;",
    );
    assert_rows_eq(&nb_cnt, &[vec![Value::Integer(2)]], "COUNT NOT BETWEEN");

    // NOT BETWEEN stays on the fallback path.
    let nb_plan = explain_plan(
        &mut db,
        "SELECT COUNT(*) FROM t WHERE x NOT BETWEEN 5 AND 15;",
    );
    assert!(
        !nb_plan.contains("VECTORIZED COLUMNAR SCAN"),
        "NOT BETWEEN should stay on fallback path, got:\n{nb_plan}"
    );

    // x NOT BETWEEN 10 AND NULL matches x < 10 -> {1, 5}.
    let nb_null = query_rows(
        &mut db,
        "SELECT x FROM t WHERE x NOT BETWEEN 10 AND NULL ORDER BY x;",
    );
    assert_rows_eq(
        &nb_null,
        &[vec![Value::Integer(1)], vec![Value::Integer(5)]],
        "NOT BETWEEN 10 AND NULL",
    );

    drop(db);
    cleanup(&path);
}

#[test]
fn between_cross_type_numeric_bounds() {
    let path = tmp_path("cross_type");
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE nums (id INTEGER, i INTEGER, r REAL);")
        .unwrap();
    db.insert_batch(
        "nums",
        vec![
            vec![Value::Integer(1), Value::Integer(-3), Value::Real(-3.5)],
            vec![Value::Integer(2), Value::Integer(-2), Value::Real(-2.0)],
            vec![Value::Integer(3), Value::Integer(0), Value::Real(0.0)],
            vec![Value::Integer(4), Value::Integer(2), Value::Real(2.0)],
            vec![Value::Integer(5), Value::Integer(3), Value::Real(3.5)],
            vec![Value::Integer(6), Value::Integer(5), Value::Real(5.0)],
            vec![Value::Integer(7), Value::Integer(6), Value::Real(5.5)],
            // 2^63 is exact in f64 (9223372036854775808.0) and strictly greater than i64::MAX
            vec![
                Value::Integer(8),
                Value::Integer(i64::MAX),
                Value::Real(9223372036854775808.0),
            ],
            vec![Value::Integer(9), Value::Null, Value::Null],
        ],
    )
    .unwrap();
    db.checkpoint().unwrap();

    // INTEGER column with REAL bounds (exact fractional and integer-valued floats)
    for (b_pred, g_pred, expected_ids) in [
        ("i BETWEEN 1.5 AND 5.5", "i >= 1.5 AND i <= 5.5", vec![4, 5, 6]),
        ("i BETWEEN 2.0 AND 5.0", "i >= 2.0 AND i <= 5.0", vec![4, 5, 6]),
        (
            "i BETWEEN -2.5 AND 2.5",
            "i >= -2.5 AND i <= 2.5",
            vec![2, 3, 4],
        ),
        ("i BETWEEN 1 AND 4.5", "i >= 1 AND i <= 4.5", vec![4, 5]),
    ] {
        let b_rows = query_rows(&mut db, &format!("SELECT id FROM nums WHERE {b_pred} ORDER BY id;"));
        let g_rows = query_rows(&mut db, &format!("SELECT id FROM nums WHERE {g_pred} ORDER BY id;"));
        let exp: Vec<Vec<Value>> = expected_ids.into_iter().map(|v| vec![Value::Integer(v)]).collect();
        assert_rows_eq(&b_rows, &exp, b_pred);
        assert_rows_eq(&b_rows, &g_rows, b_pred);

        let b_cnt = query_rows(&mut db, &format!("SELECT COUNT(*) FROM nums WHERE {b_pred};"));
        let g_cnt = query_rows(&mut db, &format!("SELECT COUNT(*) FROM nums WHERE {g_pred};"));
        assert_rows_eq(&b_cnt, &g_cnt, &format!("COUNT {b_pred}"));
    }

    // REAL column with exact-in-f64 INTEGER bounds -> vectorized and exact
    for (b_pred, g_pred, expected_ids) in [
        ("r BETWEEN 2 AND 5", "r >= 2 AND r <= 5", vec![4, 5, 6]),
        ("r BETWEEN -3 AND 0", "r >= -3 AND r <= 0", vec![2, 3]),
        ("r BETWEEN 2 AND 5.5", "r >= 2 AND r <= 5.5", vec![4, 5, 6, 7]),
    ] {
        let b_rows = query_rows(&mut db, &format!("SELECT id FROM nums WHERE {b_pred} ORDER BY id;"));
        let g_rows = query_rows(&mut db, &format!("SELECT id FROM nums WHERE {g_pred} ORDER BY id;"));
        let exp: Vec<Vec<Value>> = expected_ids.into_iter().map(|v| vec![Value::Integer(v)]).collect();
        assert_rows_eq(&b_rows, &exp, b_pred);
        assert_rows_eq(&b_rows, &g_rows, b_pred);

        let agg_sql = format!("SELECT COUNT(*), MIN(r), MAX(r) FROM nums WHERE {b_pred};");
        let g_agg_sql = format!("SELECT COUNT(*), MIN(r), MAX(r) FROM nums WHERE {g_pred};");
        let a_b = query_rows(&mut db, &agg_sql);
        let a_g = query_rows(&mut db, &g_agg_sql);
        assert_rows_eq(&a_b, &a_g, &format!("agg {b_pred}"));

        let plan = explain_plan(&mut db, &agg_sql);
        assert!(
            plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
            "expected vectorized plan for `{agg_sql}`, got:\n{plan}"
        );
    }

    // REAL column with non-lossless i64::MAX bound (9223372036854775807):
    // 9223372036854775808.0 (2^63) MUST NOT match `r BETWEEN 0 AND 9223372036854775807`.
    let hi_between = query_rows(
        &mut db,
        "SELECT COUNT(*) FROM nums WHERE r BETWEEN 0 AND 9223372036854775807;",
    );
    let hi_range = query_rows(
        &mut db,
        "SELECT COUNT(*) FROM nums WHERE r >= 0 AND r <= 9223372036854775807;",
    );
    let hi_ids = query_rows(
        &mut db,
        "SELECT id FROM nums WHERE r BETWEEN 0 AND 9223372036854775807 ORDER BY id;",
    );
    // Rows 3 (0.0), 4 (2.0), 5 (3.5), 6 (5.0), 7 (5.5); excludes row 8 (2^63) and row 9 (NULL).
    assert_rows_eq(&hi_between, &[vec![Value::Integer(5)]], "REAL <= i64::MAX");
    assert_rows_eq(&hi_between, &hi_range, "REAL <= i64::MAX vs range");
    assert_eq!(hi_ids.len(), 5);

    drop(db);
    cleanup(&path);
}

#[test]
fn between_multipage_zonemap_pruning_and_parallel_vectorized_explain() {
    let path = tmp_path("multipage_zm");
    let opts = DbOptions {
        page_rows: 128,
        parallel_workers: 4,
        ..Default::default()
    };
    let mut db = Database::open_with_options(&path, opts).unwrap();
    db.execute("CREATE TABLE events (ts INTEGER, score REAL, tag TEXT, val INTEGER);")
        .unwrap();

    // 10 sorted pages (1280 rows) so BETWEEN prunes most pages via zone maps
    // while leaving >= 4 candidate pages to also exercise parallel workers.
    let mut batch = Vec::with_capacity(1280);
    for i in 0..1280i64 {
        batch.push(vec![
            Value::Integer(i),
            Value::Real(i as f64 * 0.25),
            Value::Text(format!("p{:02}", i / 128)),
            Value::Integer(i * 2),
        ]);
    }
    db.insert_batch("events", batch).unwrap();
    db.checkpoint().unwrap();

    // Integer BETWEEN spanning middle 5 pages (prunes 5 pages via zone map, scans 5 in parallel)
    let between_agg =
        "SELECT COUNT(*), AVG(val), MIN(val), MAX(val) FROM events WHERE ts BETWEEN 300 AND 850;";
    let range_agg =
        "SELECT COUNT(*), AVG(val), MIN(val), MAX(val) FROM events WHERE ts >= 300 AND ts <= 850;";

    let r_b = query_rows(&mut db, between_agg);
    let r_g = query_rows(&mut db, range_agg);
    assert_rows_eq(&r_b, &r_g, "multipage int BETWEEN vs range");
    assert_rows_eq(
        &r_b,
        &[vec![
            Value::Integer(551),
            Value::Real(1150.0),
            Value::Integer(600),
            Value::Integer(1700),
        ]],
        "multipage int BETWEEN values",
    );

    let plan_b = explain_plan(&mut db, between_agg);
    let plan_g = explain_plan(&mut db, range_agg);
    assert!(
        plan_b.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
        "expected vectorized plan for BETWEEN, got:\n{plan_b}"
    );
    assert!(
        plan_b.contains("total_pages=10"),
        "expected 10 total pages, got:\n{plan_b}"
    );
    assert!(
        plan_b.contains("zonemap=5") && plan_b.contains("scanned=5"),
        "expected zone map pruning (5 pruned, 5 scanned), got:\n{plan_b}"
    );
    assert_eq!(
        plan_b, plan_g,
        "BETWEEN and >= AND <= should produce identical vectorized plans"
    );

    // Real BETWEEN with zone map pruning + vectorized scan
    let real_between = "SELECT COUNT(*), MIN(score), MAX(score) FROM events WHERE score BETWEEN 100.0 AND 150.0;";
    let real_range = "SELECT COUNT(*), MIN(score), MAX(score) FROM events WHERE score >= 100.0 AND score <= 150.0;";
    assert_rows_eq(
        &query_rows(&mut db, real_between),
        &query_rows(&mut db, real_range),
        "multipage real BETWEEN",
    );
    let real_plan = explain_plan(&mut db, real_between);
    assert!(
        real_plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
        "expected vectorized plan for real BETWEEN, got:\n{real_plan}"
    );
    assert!(
        !real_plan.contains("zonemap=0"),
        "expected zone map pruning for real BETWEEN, got:\n{real_plan}"
    );

    // Text BETWEEN with zone map pruning + vectorized scan
    let text_between = "SELECT tag, COUNT(*) FROM events WHERE tag BETWEEN 'p03' AND 'p05' GROUP BY tag ORDER BY tag;";
    let text_range = "SELECT tag, COUNT(*) FROM events WHERE tag >= 'p03' AND tag <= 'p05' GROUP BY tag ORDER BY tag;";
    let tb_rows = query_rows(&mut db, text_between);
    let tr_rows = query_rows(&mut db, text_range);
    assert_rows_eq(&tb_rows, &tr_rows, "multipage text BETWEEN");
    assert_rows_eq(
        &tb_rows,
        &[
            vec![Value::Text("p03".into()), Value::Integer(128)],
            vec![Value::Text("p04".into()), Value::Integer(128)],
            vec![Value::Text("p05".into()), Value::Integer(128)],
        ],
        "multipage text BETWEEN expected groups",
    );
    let text_plan = explain_plan(&mut db, text_between);
    assert!(
        text_plan.contains("VECTORIZED COLUMNAR SCAN + STREAMING HASH AGGREGATE"),
        "expected vectorized plan for text BETWEEN, got:\n{text_plan}"
    );
    assert!(
        text_plan.contains("zonemap=7") && text_plan.contains("scanned=3"),
        "expected 7 pages pruned and 3 scanned for text BETWEEN, got:\n{text_plan}"
    );

    // Plain SELECT (non-aggregate) still prunes pages via zone map and returns identical rows.
    let plain_plan = explain_plan(
        &mut db,
        "SELECT ts FROM events WHERE ts BETWEEN 300 AND 305 ORDER BY ts;",
    );
    assert!(
        plain_plan.contains("zonemap=9") && plain_plan.contains("scanned=1"),
        "expected plain SELECT BETWEEN to prune 9/10 pages, got:\n{plain_plan}"
    );

    drop(db);
    cleanup(&path);
}
