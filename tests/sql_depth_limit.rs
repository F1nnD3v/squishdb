//! Deeply nested SQL must fail with an error, not overflow the stack.
//!
//! A stack overflow aborts the whole process, so every check runs on a thread
//! with a 2 MiB stack (the default for Rust test threads and spawned threads).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::sql::{parse_sql, MAX_EXPR_DEPTH};
use squishdb::types::Value;
use squishdb::{Database, QueryResult};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn remove_db_files(path: &Path) {
    let _ = std::fs::remove_file(path);
    for suffix in ["-wal", ".lock"] {
        let mut s = path.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn tmp_path(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "squishdb_depth_{}_{}_{}.sqdb",
        name,
        std::process::id(),
        n
    ));
    remove_db_files(&p);
    p
}

fn on_small_stack<F: FnOnce() + Send + 'static>(f: F) {
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

/// Builds `SELECT <expr> FROM t;` with the expression nested `depth` times.
fn nested_select(shape: &str, depth: usize) -> String {
    let (open, close) = match shape {
        "parens" => ("(", ")"),
        "not" => ("NOT ", ""),
        "neg" => ("-(", ")"),
        "bare_neg" => ("- ", ""),
        "case" => ("CASE WHEN 1 = 1 THEN ", " ELSE 0 END"),
        "subquery" => ("1 IN (SELECT ", " FROM t)"),
        "in_list" => ("1 IN (", ")"),
        "aggregate" => ("SUM(", ")"),
        "window" => ("SUM(1) OVER (PARTITION BY ", ")"),
        _ => unreachable!(),
    };
    format!(
        "SELECT {}1{} FROM t;",
        open.repeat(depth),
        close.repeat(depth)
    )
}

fn nested_derived_table(depth: usize) -> String {
    format!(
        "{}SELECT * FROM t{};",
        "SELECT * FROM (".repeat(depth),
        ")".repeat(depth)
    )
}

fn nested_join_subquery(depth: usize) -> String {
    format!(
        "{}SELECT * FROM t{};",
        "SELECT * FROM t JOIN (".repeat(depth),
        ") ON 1 = 1".repeat(depth)
    )
}

fn nested_left_join_subquery(depth: usize) -> String {
    format!(
        "{}SELECT * FROM t{};",
        "SELECT * FROM t LEFT JOIN (".repeat(depth),
        ") ON 1 = 1".repeat(depth)
    )
}

fn nested_in_subquery(depth: usize) -> String {
    nested_select("subquery", depth)
}

fn nested_cte(depth: usize) -> String {
    let mut sql = String::new();
    for i in 0..depth {
        sql.push_str(&format!("WITH c{} AS (", i));
    }
    sql.push_str("SELECT * FROM t");
    for i in (0..depth).rev() {
        sql.push_str(&format!(") SELECT * FROM c{}", i));
    }
    sql.push(';');
    sql
}

const PARSE_EXPR_SHAPES: [&str; 9] = [
    "parens",
    "not",
    "neg",
    "bare_neg",
    "case",
    "subquery",
    "in_list",
    "aggregate",
    "window",
];

const EXEC_EXPR_SHAPES: [&str; 7] = [
    "parens",
    "not",
    "neg",
    "bare_neg",
    "case",
    "subquery",
    "in_list",
];

#[test]
fn nesting_past_the_limit_is_an_error() {
    on_small_stack(|| {
        for shape in PARSE_EXPR_SHAPES {
            for depth in [MAX_EXPR_DEPTH + 1, 1_000, 100_000] {
                let sql = nested_select(shape, depth);
                let err = parse_sql(&sql).expect_err(shape);
                assert!(
                    err.to_string().contains("nested too deeply"),
                    "{} at depth {}: unexpected error {}",
                    shape,
                    depth,
                    err
                );
            }
        }
    });
}

#[test]
fn nested_queries_past_the_limit_are_an_error() {
    on_small_stack(|| {
        let query_shapes: [(&str, fn(usize) -> String); 3] = [
            ("derived_table", nested_derived_table),
            ("join_subquery", nested_join_subquery),
            ("nested_cte", nested_cte),
        ];
        // Each SELECT or WITH consumes 2 depth units, so MAX_EXPR_DEPTH / 2
        // nested wrappers (MAX_EXPR_DEPTH / 2 + 1 total queries) exceed the cap.
        let just_over = MAX_EXPR_DEPTH / 2;
        for (name, build) in query_shapes {
            for depth in [just_over, 1_000, 10_000] {
                let sql = build(depth);
                let err = parse_sql(&sql).expect_err(name);
                assert!(
                    err.to_string().contains("nested too deeply"),
                    "{} at depth {}: unexpected error {}",
                    name,
                    depth,
                    err
                );
            }
        }
    });
}

#[test]
fn nesting_below_the_limit_still_runs() {
    on_small_stack(|| {
        let path = tmp_path("below");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t (id) VALUES (1);")
            .unwrap();
        // A subquery uses 3 depth units per level (2 for SELECT + 1 for expr),
        // so test both an odd and an even depth well within the cap.
        for depth in [MAX_EXPR_DEPTH / 4 - 1, MAX_EXPR_DEPTH / 4] {
            for shape in EXEC_EXPR_SHAPES {
                let sql = nested_select(shape, depth);
                let out = db
                    .execute(&sql)
                    .unwrap_or_else(|e| panic!("{} at depth {}: {}", shape, depth, e));
                let rows = match out.last() {
                    Some(QueryResult::Rows { rows, .. }) => rows.clone(),
                    other => panic!("{}: expected rows, got {:?}", shape, other),
                };
                assert_eq!(rows.len(), 1, "{}", shape);
                let want = match shape {
                    // An even number of NOTs or minus signs gives back 1.
                    "not" | "neg" | "bare_neg" if depth % 2 == 1 => {
                        Value::Integer(if shape == "not" { 0 } else { -1 })
                    }
                    _ => Value::Integer(1),
                };
                assert_eq!(
                    format!("{:?}", rows[0][0]),
                    format!("{:?}", want),
                    "{} at depth {}",
                    shape,
                    depth
                );
            }
        }
        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn max_accepted_nested_queries_execute_without_stack_overflow() {
    on_small_stack(|| {
        let path = tmp_path("max_queries");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t (id) VALUES (1);")
            .unwrap();

        // MAX_EXPR_DEPTH / 2 - 1 nested wrappers produce MAX_EXPR_DEPTH / 2
        // total queries, which hits MAX_EXPR_DEPTH exactly. For IN subqueries
        // each level costs 3 units (2 for SELECT + 1 for expr) on top of the
        // outer SELECT (2) and outer expr (1), so max is (MAX_EXPR_DEPTH - 3) / 3.
        let max_query_depth = MAX_EXPR_DEPTH / 2 - 1;
        let max_in_subquery_depth = (MAX_EXPR_DEPTH - 3) / 3;
        let query_shapes: [(&str, usize, fn(usize) -> String); 5] = [
            ("derived_table", max_query_depth, nested_derived_table),
            ("join_subquery", max_query_depth, nested_join_subquery),
            ("left_join_subquery", max_query_depth, nested_left_join_subquery),
            ("nested_cte", max_query_depth, nested_cte),
            ("in_subquery", max_in_subquery_depth, nested_in_subquery),
        ];

        for (name, max_depth, build) in query_shapes {
            let sql = build(max_depth);
            assert!(
                parse_sql(&sql).is_ok(),
                "{} at max depth {} should parse",
                name,
                max_depth
            );
            let over_err = parse_sql(&build(max_depth + 1)).expect_err(name);
            assert!(
                over_err.to_string().contains("nested too deeply"),
                "{} at depth {}: unexpected error {}",
                name,
                max_depth + 1,
                over_err
            );
            let out = db
                .execute(&sql)
                .unwrap_or_else(|e| panic!("{} at max depth {}: {}", name, max_depth, e));
            let rows = match out.last() {
                Some(QueryResult::Rows { rows, .. }) => rows.clone(),
                other => panic!("{}: expected rows, got {:?}", name, other),
            };
            assert_eq!(rows.len(), 1, "{}", name);
            assert_eq!(
                format!("{:?}", rows[0][0]),
                format!("{:?}", Value::Integer(1)),
                "{} at max depth {}",
                name,
                max_depth
            );
        }

        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn deep_nesting_in_check_constraint_is_an_error() {
    on_small_stack(|| {
        let mut e = String::from("x > 0");
        for _ in 0..10_000 {
            e = format!("({})", e);
        }
        let err = squishdb::sql::parse_expr_str(&e).expect_err("deep CHECK expression");
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        // Also test column-level and table-level CHECK constraints via parse_sql.
        let col_check = format!("CREATE TABLE t (x INTEGER CHECK ({}));", e);
        let err = parse_sql(&col_check).expect_err("deep column CHECK via parse_sql");
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        let tbl_check = format!("CREATE TABLE t (x INTEGER, CHECK ({}));", e);
        let err = parse_sql(&tbl_check).expect_err("deep table CHECK via parse_sql");
        assert!(err.to_string().contains("nested too deeply"), "{}", err);
    });
}

#[test]
fn sequential_nested_statements_do_not_leak_depth() {
    on_small_stack(|| {
        // Each statement hits MAX_EXPR_DEPTH (2 for SELECT + 1 for expr + 61 parens).
        // Parsing 100 statements in one call must succeed without leaking depth.
        let one_expr = nested_select("parens", MAX_EXPR_DEPTH - 3);
        let stmts = parse_sql(&one_expr.repeat(100))
            .expect("100 sequential nested expression statements should parse");
        assert_eq!(stmts.len(), 100);

        // Same check for 100 sequential max-depth derived-table queries.
        let one_query = nested_derived_table(MAX_EXPR_DEPTH / 2 - 1);
        let stmts = parse_sql(&one_query.repeat(100))
            .expect("100 sequential nested query statements should parse");
        assert_eq!(stmts.len(), 100);
    });
}
