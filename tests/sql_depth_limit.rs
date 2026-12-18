//! Deeply nested SQL must fail with an error, not overflow the stack.
//!
//! A stack overflow aborts the whole process, so every check runs on a thread
//! with a 2 MiB stack (the default for Rust test threads and spawned threads).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::sql::{parse_sql, MAX_EXPR_DEPTH};
use squishdb::types::Value;
use squishdb::{Database, QueryResult};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn tmp_path(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "squishdb_depth_{}_{}_{}.sqdb",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_file(&p);
    for suffix in ["-wal", ".lock"] {
        let mut s = p.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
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
        "case" => ("CASE WHEN 1 = 1 THEN ", " ELSE 0 END"),
        "subquery" => ("1 IN (SELECT ", " FROM t)"),
        _ => unreachable!(),
    };
    format!("SELECT {}1{} FROM t;", open.repeat(depth), close.repeat(depth))
}

const SHAPES: [&str; 5] = ["parens", "not", "neg", "case", "subquery"];

#[test]
fn nesting_past_the_limit_is_an_error() {
    on_small_stack(|| {
        for shape in SHAPES {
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
fn nesting_below_the_limit_still_runs() {
    on_small_stack(|| {
        let path = tmp_path("below");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t (id) VALUES (1);")
            .unwrap();
        // A minus sign or a subquery uses more than one level, so divide by 3.
        let depth = MAX_EXPR_DEPTH / 3;
        for shape in SHAPES {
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
                "not" | "neg" if depth % 2 == 1 => Value::Integer(if shape == "not" { 0 } else { -1 }),
                _ => Value::Integer(1),
            };
            assert_eq!(format!("{:?}", rows[0][0]), format!("{:?}", want), "{} at depth {}", shape, depth);
        }
        drop(db);
        let _ = std::fs::remove_file(&path);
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
    });
}
