//! Deeply nested SQL must fail with an error, not overflow the stack.
//!
//! A stack overflow aborts the whole process, so every check runs on a thread
//! with a 2 MiB stack (the default for Rust test threads and spawned threads).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::sql::{
    parse_sql, AggFunc, BinOp, CteDef, Expr, ScalarFunc, SelectItem, SelectStmt, TableFactor,
    TableRef, MAX_EXPR_DEPTH,
};
use squishdb::types::{Error, Value};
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
        "first" => ("FIRST(", ", 1)"),
        "last" => ("LAST(1, ", ")"),
        "time_bucket" => ("TIME_BUCKET(1, ", ")"),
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

const PARSE_EXPR_SHAPES: [&str; 12] = [
    "parens",
    "not",
    "neg",
    "bare_neg",
    "case",
    "subquery",
    "in_list",
    "aggregate",
    "first",
    "last",
    "time_bucket",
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

fn or_chain_where(terms: usize) -> String {
    let mut sql = String::from("SELECT id FROM t WHERE ");
    for i in 0..terms {
        if i > 0 {
            sql.push_str(" OR ");
        }
        sql.push_str(&format!("id = {}", i));
    }
    sql.push(';');
    sql
}

fn and_chain_where(terms: usize) -> String {
    let mut sql = String::from("SELECT id FROM t WHERE ");
    for i in 0..terms {
        if i > 0 {
            sql.push_str(" AND ");
        }
        sql.push_str(&format!("id >= {}", i % 2));
    }
    sql.push(';');
    sql
}

fn arith_chain_select(op: &str, terms: usize) -> String {
    let mut sql = String::from("SELECT ");
    let first = if op == "-" || op == "/" { "1000" } else { "1" };
    sql.push_str(first);
    for _ in 1..terms {
        sql.push(' ');
        sql.push_str(op);
        sql.push_str(" 1");
    }
    sql.push_str(" FROM t;");
    sql
}

#[test]
fn long_flat_or_chains_fail_with_in_hint() {
    on_small_stack(|| {
        let path = tmp_path("long_or");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t (id) VALUES (1);")
            .unwrap();

        for terms in [MAX_EXPR_DEPTH - 2, 2_000, 10_000] {
            let sql = or_chain_where(terms);
            let err = db.execute(&sql).expect_err("long OR chain must fail");
            assert!(
                matches!(err, Error::Sql(_)),
                "expected Error::Sql for {} OR terms, got {:?}",
                terms,
                err
            );
            let msg = err.to_string();
            assert!(
                msg.contains("nested too deeply") && msg.contains("IN (...)"),
                "OR chain of {} terms produced unexpected error: {}",
                terms,
                msg
            );
        }

        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn long_flat_binary_chains_for_all_ops_fail_cleanly() {
    on_small_stack(|| {
        for terms in [2_000, 10_000] {
            let err = parse_sql(&and_chain_where(terms)).expect_err("long AND chain");
            assert!(matches!(err, Error::Sql(_)), "{:?}", err);
            let msg = err.to_string();
            assert!(
                msg.contains("nested too deeply") && !msg.contains("IN (...)"),
                "AND chain produced unexpected error: {}",
                msg
            );

            for op in ["+", "-", "*", "/"] {
                let sql = arith_chain_select(op, terms);
                let err = parse_sql(&sql).expect_err(op);
                assert!(matches!(err, Error::Sql(_)), "{} {:?}", op, err);
                let msg = err.to_string();
                assert!(
                    msg.contains("nested too deeply") && !msg.contains("IN (...)"),
                    "op {} ({} terms): {}",
                    op,
                    terms,
                    msg
                );
            }
        }
    });
}

#[test]
fn hundred_thousand_term_chain_and_deep_expr_drop_do_not_overflow() {
    on_small_stack(|| {
        // 100,000-term flat OR chain fails cleanly during parsing without stack overflow.
        let sql = or_chain_where(100_000);
        let err = parse_sql(&sql).expect_err("100,000-term OR chain");
        assert!(matches!(err, Error::Sql(_)), "{:?}", err);
        assert!(err.to_string().contains("IN (...)"), "{}", err);

        // Dropping a programmatically built 100,000-node Binary tree uses iterative Drop.
        let mut expr = Expr::Literal(Value::Integer(0));
        for i in 1..100_000 {
            expr = Expr::Binary {
                left: Box::new(expr),
                op: BinOp::Or,
                right: Box::new(Expr::Literal(Value::Integer(i))),
            };
        }
        drop(expr);
    });
}

#[test]
fn function_calls_count_the_deepest_argument() {
    on_small_stack(|| {
        // SELECT costs two levels, the expression one and the call one.
        let chain = "1+".repeat(MAX_EXPR_DEPTH - 4) + "1";
        for call in [
            format!("FIRST({chain}, 1)"),
            format!("LAST(1, {chain})"),
            format!("TIME_BUCKET({chain}, 1, 's')"),
            format!("TIME_BUCKET(1, {chain})"),
            format!("NOW({chain})"),
            format!("CAST({chain} AS INTEGER)"),
        ] {
            parse_sql(&format!("SELECT {call} FROM t")).unwrap();
            let err = parse_sql(&format!("SELECT {call} + 1 FROM t")).unwrap_err();
            assert!(matches!(err, Error::Sql(_)));
            assert!(err.to_string().contains("nested too deeply"), "{err}");
        }
    });
}

#[test]
fn deep_time_series_expressions_drop_on_a_small_stack() {
    on_small_stack(|| {
        let leaf = || Expr::Literal(Value::Integer(1));
        let mut expr = leaf();
        for _ in 0..10_000 {
            expr = Expr::Function {
                func: ScalarFunc::TimeBucket,
                args: vec![leaf(), expr],
            };
            expr = Expr::Aggregate(AggFunc::First(Box::new(expr), Box::new(leaf())));
            expr = Expr::Aggregate(AggFunc::Last(Box::new(leaf()), Box::new(expr)));
            expr = Expr::Cast {
                expr: Box::new(expr),
                target_type: squishdb::types::ColumnType::Integer,
            };
        }
        drop(expr);
    });
}

#[test]
fn mixed_nesting_and_binary_chains_respect_combined_cap() {
    on_small_stack(|| {
        let path = tmp_path("mixed_chain");
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY); INSERT INTO t (id) VALUES (40);")
            .unwrap();

        // Outer SELECT (2) + WHERE expr (1) + 20 parens = 23 depth units.
        // Remaining budget is MAX_EXPR_DEPTH - 23 = 41 OR terms (height 41).
        let parens = 20;
        let max_terms = MAX_EXPR_DEPTH - 3 - parens;
        let build_wrapped = |terms: usize| {
            let mut chain = String::new();
            for i in 0..terms {
                if i > 0 {
                    chain.push_str(" OR ");
                }
                chain.push_str(&format!("id = {}", i));
            }
            format!(
                "SELECT id FROM t WHERE {}{}{};",
                "(".repeat(parens),
                chain,
                ")".repeat(parens)
            )
        };

        let ok_sql = build_wrapped(max_terms);
        let out = db
            .execute(&ok_sql)
            .unwrap_or_else(|e| panic!("{} parens + {} OR terms failed: {}", parens, max_terms, e));
        match out.last() {
            Some(QueryResult::Rows { rows, .. }) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(format!("{:?}", rows[0][0]), format!("{:?}", Value::Integer(40)));
            }
            other => panic!("expected rows, got {:?}", other),
        }

        let over_err = parse_sql(&build_wrapped(max_terms + 1))
            .expect_err("parens + OR chain past cap must fail");
        assert!(over_err.to_string().contains("IN (...)"), "{}", over_err);

        // Chained parenthesized groups cannot hide accumulated tree height:
        // (((1 + ... + 1) + ... + 1) ...) with 4 groups of 20 additions has height 80.
        let mut grouped = String::from("1");
        for _ in 0..4 {
            grouped = format!("({}{})", grouped, " + 1".repeat(20));
        }
        let grouped_sql = format!("SELECT {} FROM t;", grouped);
        let err = parse_sql(&grouped_sql).expect_err("chained parenthesized additions must fail");
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        // Mixed flat operators (*, +, =, AND, OR) share one tree depth budget.
        let mixed_sql = format!(
            "SELECT id FROM t WHERE {} + {} = 1 AND {} OR {};",
            vec!["1"; 18].join(" * "),
            vec!["1"; 18].join(" + "),
            vec!["id >= 0"; 18].join(" AND "),
            vec!["id = 0"; 18].join(" OR "),
        );
        let err = parse_sql(&mixed_sql).expect_err("mixed flat operator chain must fail");
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        // 15 nested derived tables (32 depth units) + WHERE (1) + 31 OR terms = 64.
        let nested_max_terms = MAX_EXPR_DEPTH - 33;
        let mut inner_chain = String::new();
        for i in 0..nested_max_terms {
            if i > 0 {
                inner_chain.push_str(" OR ");
            }
            inner_chain.push_str(&format!("id = {}", i + 10));
        }
        let nested_sql = format!(
            "{}SELECT id FROM t WHERE {}{};",
            "SELECT * FROM (".repeat(15),
            inner_chain,
            ")".repeat(15)
        );
        let out = db.execute(&nested_sql).expect("nested query + OR chain at cap");
        match out.last() {
            Some(QueryResult::Rows { rows, .. }) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(format!("{:?}", rows[0][0]), format!("{:?}", Value::Integer(40)));
            }
            other => panic!("expected rows, got {:?}", other),
        }

        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn binary_chains_at_exact_limit_execute_on_small_stack() {
    on_small_stack(|| {
        let path = tmp_path("chain_at_limit");
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY); \
             INSERT INTO t (id) VALUES (0), (30), (60), (99);",
        )
        .unwrap();

        // SELECT (2) + WHERE expr (1) leaves MAX_EXPR_DEPTH - 3 = 61 levels.
        // Each `id = k` has height 1, so 61 OR terms have height 61 (3 + 61 = 64).
        let max_cmp_terms = MAX_EXPR_DEPTH - 3;
        let or_ok = or_chain_where(max_cmp_terms);
        assert!(parse_sql(&or_chain_where(max_cmp_terms + 1)).is_err());

        let out = db.execute(&or_ok).expect("OR chain at exact limit");
        match out.last() {
            Some(QueryResult::Rows { rows, .. }) => {
                assert_eq!(rows.len(), 3);
            }
            other => panic!("expected rows, got {:?}", other),
        }

        let and_ok = and_chain_where(max_cmp_terms);
        assert!(parse_sql(&and_chain_where(max_cmp_terms + 1)).is_err());
        let out = db.execute(&and_ok).expect("AND chain at exact limit");
        match out.last() {
            Some(QueryResult::Rows { rows, .. }) => {
                // `id >= 0 AND id >= 1 ...` matches 30, 60, 99.
                assert_eq!(rows.len(), 3);
            }
            other => panic!("expected rows, got {:?}", other),
        }

        // Arithmetic leaves have height 0, so MAX_EXPR_DEPTH - 3 operators
        // (MAX_EXPR_DEPTH - 2 terms) hit height 61 exactly.
        let max_arith_terms = MAX_EXPR_DEPTH - 2;
        let expected: [(&str, i64); 4] = [
            ("+", max_arith_terms as i64),
            ("-", 1000 - (max_arith_terms as i64 - 1)),
            ("*", 1),
            ("/", 1000),
        ];
        for (op, want) in expected {
            let ok_sql = arith_chain_select(op, max_arith_terms);
            assert!(
                parse_sql(&arith_chain_select(op, max_arith_terms + 1)).is_err(),
                "op {} past limit must fail",
                op
            );
            let out = db
                .execute(&ok_sql)
                .unwrap_or_else(|e| panic!("op {} at limit failed: {}", op, e));
            match out.last() {
                Some(QueryResult::Rows { rows, .. }) => {
                    assert_eq!(rows.len(), 4, "op {}", op);
                    assert_eq!(
                        format!("{:?}", rows[0][0]),
                        format!("{:?}", Value::Integer(want)),
                        "op {}",
                        op
                    );
                }
                other => panic!("op {}: expected rows, got {:?}", op, other),
            }
        }

        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn long_in_list_succeeds_without_hitting_depth_limit() {
    on_small_stack(|| {
        let path = tmp_path("long_in_list");
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY); \
             INSERT INTO t (id) VALUES (0), (42), (2500), (4999), (9999);",
        )
        .unwrap();

        for list_len in [2_501usize, 5_000usize] {
            let items = (0..list_len)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!("SELECT id FROM t WHERE id IN ({}) ORDER BY id;", items);
            let out = db
                .execute(&sql)
                .unwrap_or_else(|e| panic!("IN list of {} items failed: {}", list_len, e));
            let rows = match out.last() {
                Some(QueryResult::Rows { rows, .. }) => rows.clone(),
                other => panic!("expected rows, got {:?}", other),
            };
            let want_ids: Vec<i64> = if list_len == 2_501 {
                vec![0, 42, 2500]
            } else {
                vec![0, 42, 2500, 4999]
            };
            let got_ids: Vec<String> = rows.iter().map(|r| format!("{:?}", r[0])).collect();
            let want_strs: Vec<String> = want_ids
                .iter()
                .map(|v| format!("{:?}", Value::Integer(*v)))
                .collect();
            assert_eq!(got_ids, want_strs, "list_len {}", list_len);
        }

        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn balanced_and_tree_in_join_stays_shallow() {
    on_small_stack(|| {
        let path = tmp_path("balanced_join_and");
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE a (id INTEGER PRIMARY KEY); \
             CREATE TABLE b (id INTEGER PRIMARY KEY); \
             INSERT INTO a (id) VALUES (1); \
             INSERT INTO b (id) VALUES (1);",
        )
        .unwrap();

        // A balanced tree of 256 AND conjuncts has height 9 (well under MAX_EXPR_DEPTH).
        // Join predicate pushdown flattens and recombines these conjuncts; combining them
        // into a left-skewed chain of depth 256 would overflow a 2 MiB debug stack.
        let mut leaves: Vec<String> = (0..256).map(|_| String::from("a.id >= 0")).collect();
        while leaves.len() > 1 {
            let mut next = Vec::with_capacity(leaves.len() / 2);
            for pair in leaves.chunks(2) {
                next.push(format!("({} AND {})", pair[0], pair[1]));
            }
            leaves = next;
        }
        let sql = format!(
            "SELECT a.id FROM a INNER JOIN b ON a.id = b.id WHERE {};",
            leaves[0]
        );
        let out = db
            .execute(&sql)
            .expect("balanced 256-conjunct AND tree in JOIN should execute");
        match out.last() {
            Some(QueryResult::Rows { rows, .. }) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(
                    format!("{:?}", rows[0][0]),
                    format!("{:?}", Value::Integer(1))
                );
            }
            other => panic!("expected rows, got {:?}", other),
        }

        drop(db);
        remove_db_files(&path);
    });
}

/// Builds `SELECT id FROM t WHERE id IN (SELECT id FROM t WHERE ... OR id = ...) OR id = ...`
/// with `in_levels` nested IN subqueries, `inner_terms` OR terms in the innermost WHERE,
/// and `outer_ors` trailing `OR id = ...` clauses on each enclosing level.
fn nested_in_subquery_with_or_chains(
    in_levels: usize,
    inner_terms: usize,
    outer_ors: usize,
    level_matches: &[i64],
) -> String {
    let mut inner_where = String::new();
    let base_match = level_matches.first().copied().unwrap_or(0);
    for i in 0..inner_terms {
        if i > 0 {
            inner_where.push_str(" OR ");
        }
        let val = if i == 0 {
            base_match
        } else {
            10_000 + i as i64
        };
        inner_where.push_str(&format!("id = {}", val));
    }
    let mut query = format!("SELECT id FROM t WHERE {}", inner_where);
    for level in 1..=in_levels {
        let match_val = level_matches.get(level).copied().unwrap_or(0);
        let mut suffix = String::new();
        for i in 0..outer_ors {
            let val = if i == 0 {
                match_val
            } else {
                (level as i64 + 1) * 10_000 + i as i64
            };
            suffix.push_str(&format!(" OR id = {}", val));
        }
        let order = if level == in_levels {
            " ORDER BY id"
        } else {
            ""
        };
        query = format!(
            "SELECT id FROM t WHERE id IN ({}){}{}",
            query, suffix, order
        );
    }
    query.push(';');
    query
}

#[test]
fn nested_in_subquery_with_or_chains_respects_combined_depth_limit() {
    on_small_stack(|| {
        let path = tmp_path("nested_in_or");
        let mut db = Database::open(&path).unwrap();
        db.execute(
            "CREATE TABLE t (id INTEGER PRIMARY KEY); \
             INSERT INTO t (id) VALUES (1), (5), (100), (200), (999);",
        )
        .unwrap();

        // 4 levels deep (3 nested IN subqueries + outer query) with 40+ OR terms per level
        // must fail cleanly with Error::Sql rather than overflowing the 2 MiB stack.
        for (in_levels, terms) in [(3usize, 40usize), (4, 45)] {
            let attack_sql = nested_in_subquery_with_or_chains(
                in_levels,
                terms,
                terms,
                &[1, 100, 200, 5, 999],
            );
            let err = db
                .execute(&attack_sql)
                .expect_err("deep nested IN subquery + OR chains must fail");
            assert!(
                matches!(err, Error::Sql(_)),
                "levels {} terms {}: expected Error::Sql, got {:?}",
                in_levels,
                terms,
                err
            );
            assert!(
                err.to_string().contains("nested too deeply"),
                "levels {} terms {}: unexpected error {}",
                in_levels,
                terms,
                err
            );
        }

        // Subquery depth must also propagate through derived tables and CTEs inside IN (...).
        let inner_or = (0..40)
            .map(|i| format!("id = {}", i))
            .collect::<Vec<_>>()
            .join(" OR ");
        let outer_or = (0..30)
            .map(|i| format!("id = {}", i))
            .collect::<Vec<_>>()
            .join(" OR ");
        let derived_in_sql = format!(
            "SELECT id FROM t WHERE id IN (SELECT id FROM (SELECT id FROM t WHERE {})) OR {};",
            inner_or, outer_or
        );
        let err = db
            .execute(&derived_in_sql)
            .expect_err("IN subquery over derived table + outer OR chain must fail");
        assert!(matches!(err, Error::Sql(_)), "{:?}", err);
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        let cte_in_sql = format!(
            "SELECT id FROM t WHERE id IN (WITH c AS (SELECT id FROM t WHERE {}) SELECT id FROM c) OR {};",
            inner_or, outer_or
        );
        let err = db
            .execute(&cte_in_sql)
            .expect_err("IN subquery with CTE + outer OR chain must fail");
        assert!(matches!(err, Error::Sql(_)), "{:?}", err);
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        // Exact boundary for 3 nested IN subqueries (4 queries total):
        // Outer SELECT (2) + WHERE expr (1) + 3 * (2 for subquery + 1 for InSubquery + 13 ORs)
        // + 13 innermost OR terms = 3 + 48 + 13 = 64 == MAX_EXPR_DEPTH.
        let at_cap_sql = nested_in_subquery_with_or_chains(3, 13, 13, &[1, 100, 200, 5]);
        let over_cap_sql = nested_in_subquery_with_or_chains(3, 14, 13, &[1, 100, 200, 5]);
        let err = parse_sql(&over_cap_sql).expect_err("one term past combined IN+OR cap must fail");
        assert!(matches!(err, Error::Sql(_)), "{:?}", err);
        assert!(err.to_string().contains("nested too deeply"), "{}", err);

        let out = db
            .execute(&at_cap_sql)
            .expect("nested IN subquery + OR chain at exact cap must execute");
        let rows = match out.last() {
            Some(QueryResult::Rows { rows, .. }) => rows.clone(),
            other => panic!("expected rows, got {:?}", other),
        };
        let got: Vec<String> = rows.iter().map(|r| format!("{:?}", r[0])).collect();
        let want: Vec<String> = [1i64, 5, 100, 200]
            .iter()
            .map(|v| format!("{:?}", Value::Integer(*v)))
            .collect();
        assert_eq!(got, want);

        drop(db);
        remove_db_files(&path);
    });
}

#[test]
fn deep_programmatic_in_subquery_and_select_drop_do_not_overflow() {
    on_small_stack(|| {
        fn bare_select(where_clause: Option<Expr>, from: TableFactor) -> SelectStmt {
            SelectStmt {
                ctes: Vec::new(),
                distinct: false,
                items: vec![SelectItem::Wildcard(None)],
                from: TableRef {
                    factor: from,
                    alias: None,
                },
                joins: Vec::new(),
                where_clause,
                group_by: Vec::new(),
                having: None,
                order_by: Vec::new(),
                limit: None,
                offset: None,
            }
        }

        // 5,000 nested Expr::InSubquery -> SelectStmt -> WHERE -> Expr::InSubquery ...
        let mut expr = Expr::Literal(Value::Integer(1));
        for _ in 0..5_000 {
            let sub = bare_select(Some(expr), TableFactor::Table("t".into()));
            expr = Expr::InSubquery {
                expr: Box::new(Expr::Column {
                    table: None,
                    name: "id".into(),
                }),
                subquery: Box::new(sub),
                negated: false,
            };
        }
        drop(expr);

        // 5,000 nested derived tables (SelectStmt -> TableFactor::Subquery -> SelectStmt ...).
        let mut derived = bare_select(None, TableFactor::Table("t".into()));
        for _ in 0..5_000 {
            derived = bare_select(None, TableFactor::Subquery(Box::new(derived)));
        }
        drop(derived);

        // 5,000 nested CTEs (SelectStmt -> CteDef -> SelectStmt ...).
        let mut cte_sel = bare_select(None, TableFactor::Table("t".into()));
        for i in 0..5_000 {
            let mut next = bare_select(None, TableFactor::Table(format!("c{}", i)));
            next.ctes.push(CteDef {
                name: format!("c{}", i),
                query: cte_sel,
            });
            cte_sel = next;
        }
        drop(cte_sel);
    });
}
