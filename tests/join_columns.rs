//! Joins read only the columns that the query names. A join of derived tables still reads all of
//! them, so it is the reference.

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

fn open(name: &str) -> (Database, TempDb) {
    let file = format!("squishdb_join_columns_{}_{}.sqdb", name, std::process::id());
    let file = TempDb(std::env::temp_dir().join(file));
    let opts = DbOptions {
        page_rows: 32,
        parallel_workers: 3,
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

/// Runs a query over `{a}`, `{b}` and `{c}` on the tables and on derived tables. Rows are compared
/// without their order, which a join does not define. Returns the row count, or `None` on an error.
fn check(db: &mut Database, query: &str) -> Option<usize> {
    let (mut tables, mut derived) = (query.to_string(), query.to_string());
    for t in ["a", "b", "c"] {
        tables = tables.replace(&format!("{{{t}}}"), &format!("t{t} AS {t}"));
        derived = derived.replace(&format!("{{{t}}}"), &format!("(SELECT * FROM t{t}) AS {t}"));
    }
    match (run(db, &tables), run(db, &derived)) {
        (Ok((columns, rows)), Ok((want_columns, want_rows))) => {
            assert_eq!(columns, want_columns, "{tables}");
            // Debug keeps -0.0 and the type of each value.
            let sorted = |rows: &[Vec<Value>]| {
                let mut rows: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
                rows.sort();
                rows
            };
            assert_eq!(sorted(&rows), sorted(&want_rows), "{tables}");
            Some(rows.len())
        }
        (Err(got), Err(want)) => {
            assert_eq!(got, want, "{tables}");
            None
        }
        (got, want) => panic!("{tables}\n  got {got:?}\n want {want:?}"),
    }
}

/// `id`, `k` and `v` exist in several tables, and `ta.late` comes from ALTER TABLE.
fn tables(db: &mut Database) {
    db.execute(
        "CREATE TABLE ta (pad TEXT, id INTEGER PRIMARY KEY, k INTEGER, v REAL, name TEXT, raw BLOB);
         CREATE TABLE tb (id INTEGER, k INTEGER, v TEXT, only_b REAL, wide TEXT);
         CREATE TABLE tc (k INTEGER UNIQUE, label TEXT);",
    )
    .unwrap();
    let text = |s: String| Value::Text(s);
    let nullable = |i: i64, v: Value| if i % 7 == 0 { Value::Null } else { v };
    let real =
        |i: i64| Value::Real([0.0, -0.0, f64::NAN, f64::INFINITY, i as f64 / 3.0][i as usize % 5]);
    let a = |i: i64| {
        let k = nullable(i, Value::Integer(i % 11));
        vec![
            text(format!("pad {i}")),
            Value::Integer(i),
            k,
            real(i),
            text(format!("n{}", i % 13)),
            Value::Blob(vec![i as u8]),
        ]
    };
    let b = |i: i64| {
        let id = [i64::MIN, i64::MAX, i % 40][if i < 2 { i as usize } else { 2 }];
        vec![
            Value::Integer(id),
            nullable(i, Value::Integer(i % 9)),
            text(format!("{}", i % 4)),
            nullable(i + 1, real(i)),
            text("w".repeat(50)),
        ]
    };
    db.bulk_insert("ta", (0..150).map(a).collect()).unwrap();
    db.bulk_insert("tb", (0..130).map(b).collect()).unwrap();
    db.bulk_insert(
        "tc",
        (0..8)
            .map(|i| vec![Value::Integer(i), text(format!("label {i}"))])
            .collect(),
    )
    .unwrap();
    db.execute(
        "ALTER TABLE ta ADD COLUMN late INTEGER DEFAULT 5;
         DELETE FROM ta WHERE id BETWEEN 32 AND 63 OR id = 5;
         UPDATE tb SET v = 'new' WHERE id = 12;
         INSERT INTO ta VALUES ('hot', 9223372036854775807, 3, -0.0, 'n1', NULL, 6);
         INSERT INTO tb VALUES (7, NULL, NULL, 1.5, 'hot');",
    )
    .unwrap();
}

const JOINS: &[&str] = &[
    "{a} JOIN {b} ON a.id = b.id",
    "{a} JOIN {b} ON b.k = a.k AND a.id > b.id",
    "{a} LEFT JOIN {b} ON a.id = b.id",
    "{a} LEFT JOIN {b} ON a.k = b.k AND b.only_b > 1",
    "{b} LEFT JOIN {a} ON a.id = b.id AND a.late = 5",
    "{a} JOIN {b} ON a.id = b.id JOIN {c} ON c.k = b.k",
    "{a} JOIN {b} ON a.id = b.id LEFT JOIN {c} ON c.k = a.k",
    "{a} LEFT JOIN {b} ON a.id = b.id LEFT JOIN {c} ON c.k = b.k",
    "{a} LEFT JOIN {b} ON a.id = b.id JOIN {c} ON label = 'label 3'",
    "{b} JOIN {c} ON 1 = 1",
    "{b} LEFT JOIN {c} ON b.id < 3",
];

#[test]
fn joins_match_joins_that_read_every_column() {
    let (mut db, _file) = open("shapes");
    tables(&mut db);
    let items = [
        "COUNT(*)",
        "1 AS one",
        "*",
        "b.*",
        "b.*, b.id AS again",
        "b.id",
        "b.v, b.v",
        "b.only_b",
        "wide",
        "SUM(b.id / 2), MAX(b.v)",
        "a.*",
        "a.name, b.only_b",
        "late",
        "a.raw, a.v",
        "c.label, b.id",
        "label",
        "a.v + b.id",
        "MIN(a.name)",
        "id",
        "k",
        "missing",
        "x.*",
        "COUNT(DISTINCT b.wide)",
        "CASE WHEN b.k > 3 THEN b.v ELSE wide END",
        "ROW_NUMBER() OVER (PARTITION BY b.k ORDER BY b.id, b.v, b.only_b, b.wide)",
    ];
    let filters = [
        "",
        " WHERE b.k <> 2",
        " WHERE b.v = '1' AND b.id >= 0",
        " WHERE only_b IS NULL",
        " WHERE a.name = 'n1' OR b.k = 4",
        " WHERE late = 6",
        " WHERE a.pad LIKE '%1%'",
        " WHERE b.id = -9223372036854775808",
        " WHERE b.id = 9999",
        " WHERE label > 'label 2'",
    ];
    let (mut failed, mut filled) = (0, 0);
    for join in JOINS {
        for item in items {
            for filter in filters {
                match check(&mut db, &format!("SELECT {item} FROM {join}{filter}")) {
                    None => failed += 1,
                    Some(rows) => filled += usize::from(rows > 0),
                }
            }
        }
    }
    assert!(
        filled > 1000 && failed > 300,
        "{filled} queries with rows, {failed} errors"
    );
}

#[test]
fn groups_orders_and_transactions_match() {
    let (mut db, _file) = open("groups");
    tables(&mut db);
    let queries = [
        "SELECT b.v, COUNT(*) FROM {a} JOIN {b} ON a.id = b.id GROUP BY b.v HAVING MAX(a.late) = 5 ORDER BY MIN(b.k), b.v",
        "SELECT a.name AS n, SUM(b.k) FROM {a} LEFT JOIN {b} ON a.id = b.id GROUP BY n ORDER BY n LIMIT 4 OFFSET 2",
        "SELECT a.id AS v FROM {a} JOIN {c} ON a.k = c.k ORDER BY v, label LIMIT 9",
        "SELECT a.id FROM {a} JOIN {c} ON a.k = c.k ORDER BY a.pad DESC LIMIT 9",
        "SELECT DISTINCT c.label FROM {a} JOIN {c} ON a.k = c.k WHERE a.id IN (SELECT id FROM tb WHERE only_b > 1)",
        "SELECT COUNT(*) FROM {a} JOIN {b} ON a.id = b.id GROUP BY missing",
        "SELECT x.id, y.name FROM ta AS x JOIN ta AS y ON x.id = y.k",
        "SELECT COUNT(*) FROM ta AS x LEFT JOIN tb AS x ON 1 = 1",
        "SELECT COUNT(*) FROM tc AS x JOIN tc AS x ON 1 = 1",
    ];
    for step in [
        "",
        "CREATE INDEX by_id ON tb(id)",
        "BEGIN",
        "DELETE FROM ta WHERE k = 1; UPDATE tb SET k = 1 WHERE id = 3",
    ] {
        db.execute(step).unwrap();
        for query in queries {
            check(&mut db, query);
        }
        for join in JOINS {
            check(
                &mut db,
                &format!("SELECT b.k, COUNT(*) FROM {join} WHERE b.id = 7 GROUP BY b.k"),
            );
        }
    }
    db.execute("ROLLBACK").unwrap();
    db.execute("DELETE FROM tb").unwrap();
    for join in JOINS {
        assert!(check(&mut db, &format!("SELECT COUNT(*), MAX(b.v) FROM {join}")).is_some());
    }
}

#[test]
fn unread_columns_do_not_count_against_the_memory_limit() {
    let (mut db, _file) = open("memory");
    db.execute(
        "CREATE TABLE big (id INTEGER, body TEXT); CREATE TABLE small (id INTEGER, body TEXT)",
    )
    .unwrap();
    let row = |i: i64| vec![Value::Integer(i), Value::Text(format!("{i:0>2000}"))];
    db.bulk_insert("big", (0..3000).map(row).collect()).unwrap();
    db.bulk_insert("small", (0..5).map(row).collect()).unwrap();
    db.execute("SET memory_limit = '2MB'").unwrap();
    let count = "SELECT COUNT(*) FROM big JOIN small ON big.id = small.id";
    assert_eq!(run(&mut db, count).unwrap().1[0][0].to_string(), "5");
    assert!(run(
        &mut db,
        "SELECT MAX(big.body) FROM big JOIN small ON big.id = small.id"
    )
    .is_err());
}
