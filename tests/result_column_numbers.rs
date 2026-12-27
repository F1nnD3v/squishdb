//! `ORDER BY 2` and `GROUP BY 2` name the second column of the result, as in SQLite. Each query with
//! a number must return what the same query with the expression returns, on every path.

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

/// `t` has several pages and buffered rows. `u` has few rows.
fn open(name: &str) -> (Database, TempDb) {
    let file = format!("squishdb_result_column_{name}_{}.sqdb", std::process::id());
    let file = TempDb(std::env::temp_dir().join(file));
    let opts = DbOptions { page_rows: 32, parallel_workers: 4, ..Default::default() };
    let mut db = Database::open_with_options(&file.0, opts).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b TEXT, r REAL); CREATE TABLE u (k INTEGER, name TEXT);")
        .unwrap();
    let row = |i: i64| {
        let n = i * 7919 % 1009;
        let a = if n % 10 == 0 { Value::Null } else { Value::Integer(n % 40) };
        vec![Value::Integer(i), a, Value::Text(format!("b{}", n % 7)), Value::Real(n as f64 / 8.0)]
    };
    db.bulk_insert("t", (0..400).map(row).collect()).unwrap();
    db.execute(
        "INSERT INTO t VALUES (900, 3, 'b9', -1.5), (901, NULL, NULL, NULL);
         INSERT INTO u VALUES (1, 'one'), (3, 'three'), (3, 'drei'), (NULL, 'none');",
    )
    .unwrap();
    (db, file)
}

fn run(db: &mut Database, sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, String> {
    match db.execute_params(sql, params).map_err(|e| e.to_string())?.pop() {
        Some(QueryResult::Rows { rows, .. }) => Ok(rows),
        other => panic!("Expected rows for `{sql}`, got {other:?}"),
    }
}

fn same(db: &mut Database, sql: &str, params: &[Value], reference: &str) {
    let (got, want) = (run(db, sql, params), run(db, reference, &[]));
    assert!(want.is_ok(), "{reference}: {want:?}");
    assert_eq!(format!("{got:?}"), format!("{want:?}"), "{sql}");
}

#[test]
fn a_number_names_a_result_column() {
    let (mut db, _file) = open("names");
    // Each `#n` becomes the number in the query, and the expression after it in the reference.
    for query in [
        "SELECT a, id FROM t ORDER BY #1{a}, #2{id}",
        "SELECT a, id FROM t ORDER BY #1{a} DESC, #2{id} DESC LIMIT 9",
        "SELECT id, a * 2 FROM t ORDER BY #2{a * 2}, id LIMIT 20 OFFSET 5",
        "SELECT id, -a AS n FROM t WHERE a > 5 ORDER BY #2{-a}, #1{id}",
        "SELECT DISTINCT b, a FROM t ORDER BY #2{a} DESC, #1{b}",
        "SELECT * FROM t ORDER BY #3{b} DESC, #1{id}",
        "SELECT * FROM t ORDER BY #4{r}, #1{id} LIMIT 7",
        "SELECT r, t.*, id AS i FROM t ORDER BY #3{t.a}, #6{t.id}",
        "SELECT b, COUNT(*) FROM t GROUP BY b ORDER BY #2{COUNT(*)} DESC, #1{b}",
        "SELECT b, COUNT(*) FROM t GROUP BY #1{b} ORDER BY #2{COUNT(*)} DESC, #1{b} LIMIT 3",
        "SELECT b, a, SUM(r) AS s FROM t GROUP BY #2{a}, #1{b} ORDER BY #3{s}, #1{b}, #2{a}",
        "SELECT a / 3 AS k, AVG(r) FROM t WHERE r > 3 GROUP BY #1{a / 3} HAVING COUNT(*) > 2 ORDER BY #1{k}",
        "SELECT TIME_BUCKET(50, id) AS w, MIN(a), MAX(id) FROM t GROUP BY #1{w} ORDER BY #2{MIN(a)} DESC, #3{MAX(id)} DESC",
        "SELECT a, AVG(r) FROM t GROUP BY #1{a} ORDER BY #2{AVG(r)} DESC, #1{a}",
        "SELECT SUM(a), MAX(r) FROM t ORDER BY #2{MAX(r)}",
        "SELECT COUNT(*) FROM t ORDER BY #1{COUNT(*)}",
        "SELECT * FROM u GROUP BY #1{k} ORDER BY #1{k}",
        "SELECT t.* FROM t JOIN u ON t.a = u.k GROUP BY #4{t.r} ORDER BY #4{t.r}",
        "SELECT u.* FROM t JOIN u ON t.a = u.k GROUP BY #1{u.k}, #2{u.name} ORDER BY #2{u.name}, #1{u.k}",
        "SELECT t.id, u.name FROM t JOIN u ON t.a = u.k ORDER BY #2{u.name}, #1{t.id}",
        "SELECT * FROM t JOIN u ON t.a = u.k ORDER BY #6{u.name}, #1{t.id}",
        "SELECT u.name, COUNT(*) FROM u LEFT JOIN t ON t.a = u.k GROUP BY #1{u.name} ORDER BY #1{u.name}",
        "SELECT x, id FROM (SELECT a AS x, id FROM t ORDER BY #2{id} DESC LIMIT 50) AS s ORDER BY #1{x}, #2{id}",
        "WITH c AS (SELECT b, SUM(a) AS s FROM t GROUP BY #1{b}) SELECT * FROM c ORDER BY #2{s}, #1{b}",
        "SELECT id FROM t WHERE a IN (SELECT k FROM u GROUP BY #1{k}) ORDER BY #1{id} DESC",
        "SELECT id, ROW_NUMBER() OVER (ORDER BY r, id) AS n FROM t ORDER BY #2{n} DESC",
        "SELECT 5, a, id FROM t ORDER BY #1{5 + 0}, #2{a}, #3{id}",
        "SELECT 7, COUNT(*) FROM t GROUP BY #1{7 + 0}",
        "SELECT id FROM t WHERE rowid < 30 ORDER BY (#1{id}) DESC",
    ] {
        let (mut sql, mut reference) = (String::new(), String::new());
        for (n, part) in query.split('#').enumerate() {
            let (number, rest) = if n == 0 { ("", part) } else { part.split_once('{').unwrap() };
            let (expr, rest) = if n == 0 { ("", rest) } else { rest.split_once('}').unwrap() };
            sql += &format!("{number}{rest}");
            reference += &format!("{expr}{rest}");
        }
        same(&mut db, &sql, &[], &reference);
    }
}

#[test]
fn a_number_ignores_equal_names() {
    let (mut db, _file) = open("aliases");
    // The alias of one column is the name of the other.
    for limit in ["", " LIMIT 11"] {
        let sql = format!("SELECT b AS a, a AS b, id FROM t ORDER BY 2, 3{limit}");
        same(&mut db, &sql, &[], &format!("SELECT b AS a, a AS b, id FROM t ORDER BY t.a, t.id{limit}"));
        let sql = format!("SELECT id AS x, a AS x FROM t ORDER BY 2, 1{limit}");
        same(&mut db, &sql, &[], &format!("SELECT id AS x, a AS x FROM t ORDER BY t.a, t.id{limit}"));
        let sql = format!("SELECT b AS a, a AS b, COUNT(*) FROM t GROUP BY 2, 1 ORDER BY 2, 1{limit}");
        let reference = format!("SELECT b AS a, a AS b, COUNT(*) FROM t GROUP BY t.a, t.b ORDER BY t.a, t.b{limit}");
        same(&mut db, &sql, &[], &reference);
        let sql = format!("SELECT MIN(r) AS b, b AS r, a FROM t GROUP BY 2, 3 ORDER BY 1, 2, 3{limit}");
        let reference = format!("SELECT MIN(r) AS b, b AS r, a FROM t GROUP BY t.b, t.a ORDER BY MIN(t.r), t.b, t.a{limit}");
        same(&mut db, &sql, &[], &reference);
    }
}

#[test]
fn a_number_out_of_range_is_an_error() {
    let (mut db, _file) = open("range");
    db.execute("CREATE TABLE empty (a INTEGER, b TEXT)").unwrap();
    for (sql, message) in [
        ("SELECT a FROM t ORDER BY 2", "ORDER BY term 1 is out of range: 2 is not between 1 and 1"),
        ("SELECT a, b FROM t ORDER BY 1, 0 LIMIT 3", "ORDER BY term 2 is out of range: 0 is not between 1 and 2"),
        ("SELECT a FROM t ORDER BY -1", "ORDER BY term 1 is out of range: -1 is not between 1 and 1"),
        ("SELECT a FROM t ORDER BY -(1)", "ORDER BY term 1 is out of range: -1 is not between 1 and 1"),
        ("SELECT a FROM t ORDER BY 99999999999", "is not between 1 and 1"),
        ("SELECT * FROM t ORDER BY 5", "is not between 1 and 4"),
        ("SELECT * FROM t ORDER BY 5 LIMIT 2", "is not between 1 and 4"),
        ("SELECT * FROM t ORDER BY 1, 0 LIMIT 2", "ORDER BY term 2 is out of range: 0 is not between 1 and 4"),
        ("SELECT * FROM t ORDER BY -1 LIMIT 2", "ORDER BY term 1 is out of range: -1 is not between 1 and 4"),
        ("SELECT * FROM t JOIN u ON t.a = u.k ORDER BY 7", "is not between 1 and 6"),
        ("SELECT COUNT(*) FROM t ORDER BY 2", "is not between 1 and 1"),
        ("SELECT b, COUNT(*) FROM t GROUP BY 3", "GROUP BY term 1 is out of range: 3 is not between 1 and 2"),
        ("SELECT b, COUNT(*) FROM t GROUP BY b, -1", "GROUP BY term 2 is out of range: -1 is not between 1 and 2"),
        ("SELECT b, COUNT(*) FROM t GROUP BY b ORDER BY 3", "is not between 1 and 2"),
        ("SELECT * FROM u GROUP BY 3", "is not between 1 and 2"),
        ("SELECT a FROM empty ORDER BY 2", "is not between 1 and 1"),
        ("SELECT * FROM empty GROUP BY 1 ORDER BY 3", "is not between 1 and 2"),
        ("SELECT b, COUNT(*) FROM t GROUP BY 2", "Aggregate functions are not allowed in GROUP BY"),
        ("SELECT * , COUNT(*) FROM t GROUP BY 5", "Aggregate functions are not allowed in GROUP BY"),
    ] {
        let got = run(&mut db, sql, &[]).expect_err(sql);
        assert!(got.contains(message), "{sql}: {got}");
    }
}

#[test]
fn other_constants_and_parameters_stay_values() {
    let (mut db, _file) = open("constants");
    let unsorted = "SELECT a, id FROM t";
    for term in ["1 + 0", "1.0", "NULL", "'1'", "'a'", "2 = 2", "CAST(2 AS INTEGER)", "-1.5"] {
        same(&mut db, &format!("SELECT a, id FROM t ORDER BY {term}"), &[], unsorted);
        same(&mut db, &format!("SELECT COUNT(*), MAX(r) FROM t GROUP BY {term}"), &[], "SELECT COUNT(*), MAX(r) FROM t");
    }
    for value in [Value::Integer(1), Value::Integer(-1), Value::Integer(9), Value::Null, Value::Text("a".into())] {
        for term in ["?", "$1", "(?)"] {
            let params = std::slice::from_ref(&value);
            same(&mut db, &format!("SELECT a, id FROM t ORDER BY {term}"), params, unsorted);
            same(&mut db, &format!("SELECT a, id FROM t ORDER BY {term} DESC, 2"), params, "SELECT a, id FROM t ORDER BY id");
            let sql = format!("SELECT COUNT(*), MAX(r) FROM t GROUP BY {term}");
            same(&mut db, &sql, params, "SELECT COUNT(*), MAX(r) FROM t");
        }
        if let Value::Integer(_) = value {
            same(&mut db, "SELECT a, id FROM t ORDER BY -?", &[value], unsorted);
        }
    }
    // In a window, a number is a constant too.
    let all_equal = "SELECT id, RANK() OVER (ORDER BY 1 + 0) FROM t";
    for order in ["1", "2 DESC", "9", "-1"] {
        same(&mut db, &format!("SELECT id, RANK() OVER (ORDER BY {order}) FROM t"), &[], all_equal);
    }
}

/// A name that several result columns have means the first one with an alias or from a `*`, as in
/// SQLite. The number is the column that it means.
#[test]
fn a_repeated_name_orders_by_the_column_of_sqlite() {
    let (mut db, _file) = open("repeated");
    for (query, column) in [
        ("SELECT id, * FROM t ORDER BY id", 1),
        ("SELECT id, * FROM t ORDER BY ID DESC LIMIT 5", 1),
        ("SELECT *, * FROM t ORDER BY id DESC", 1),
        ("SELECT id, id FROM t ORDER BY id DESC", 1),
        ("SELECT id, id, a FROM t ORDER BY id DESC LIMIT 5 OFFSET 2", 1),
        ("SELECT id, r AS id FROM t ORDER BY id", 2),
        ("SELECT id, r AS id FROM t ORDER BY id LIMIT 6", 2),
        ("SELECT r AS id, * FROM t ORDER BY id", 1),
        ("SELECT *, r AS id FROM t ORDER BY id", 1),
        ("SELECT *, r AS id FROM t ORDER BY id DESC LIMIT 6", 1),
        ("SELECT r AS x, id AS x FROM t ORDER BY x", 1),
        ("SELECT r AS x, id AS x FROM t ORDER BY x LIMIT 6", 1),
        ("SELECT DISTINCT id, * FROM t ORDER BY id DESC", 1),
        ("SELECT id, *, ROW_NUMBER() OVER (PARTITION BY b) AS n FROM t ORDER BY id DESC", 1),
        ("SELECT t.id, * FROM t JOIN u ON t.a = u.k ORDER BY id DESC", 1),
        ("SELECT u.k, x.* FROM (SELECT id AS k, a FROM t) AS x JOIN u ON x.a = u.k ORDER BY k", 2),
        ("SELECT * FROM u JOIN (SELECT id AS k, a FROM t) AS x ON x.a = u.k ORDER BY k", 1),
        ("SELECT u.k, x.k AS k FROM (SELECT id AS k, a FROM t) AS x JOIN u ON x.a = u.k ORDER BY k", 2),
        // SQLite calls this name ambiguous.
        ("SELECT x.a, x.k FROM (SELECT id AS k, a FROM t) AS x JOIN u ON x.a = u.k ORDER BY k DESC", 2),
        ("SELECT id, COUNT(*), id FROM t GROUP BY id ORDER BY id DESC", 1),
        ("SELECT a, SUM(id) AS a FROM t GROUP BY a ORDER BY a", 2),
        ("SELECT a, SUM(id) AS a FROM t GROUP BY a ORDER BY a LIMIT 4", 2),
        ("SELECT b, SUM(id) AS x, MIN(id) AS x FROM t GROUP BY b ORDER BY x", 2),
        ("SELECT AVG(r) AS a, a, b FROM t GROUP BY a, b ORDER BY a", 1),
        ("SELECT *, 0 - id AS id FROM t GROUP BY id ORDER BY id", 1),
        ("SELECT id * 2, 0 - id, expr FROM (SELECT id, r AS expr FROM t) AS x ORDER BY expr", 3),
    ] {
        let (head, tail) = query.rsplit_once(" ORDER BY ").unwrap();
        let rest = tail.split_once(' ').map_or("", |(_, rest)| rest);
        same(&mut db, query, &[], &format!("{head} ORDER BY {column} {rest}"));
    }
    // Two columns of the tables have the name, and neither an alias nor a `*` picks one.
    for query in [
        "SELECT u.k, x.k FROM (SELECT id AS k, a FROM t) AS x JOIN u ON x.a = u.k ORDER BY k",
        "SELECT u.k, x.k FROM (SELECT id AS k, a FROM t) AS x JOIN u ON x.a = 0 - 1 ORDER BY k",
        "SELECT u.k, x.k, COUNT(*) FROM (SELECT id AS k, a FROM t) AS x JOIN u ON x.a = u.k GROUP BY u.k, x.k ORDER BY k",
    ] {
        let error = run(&mut db, query, &[]).unwrap_err();
        assert!(error.contains("Ambiguous column 'k'"), "{query}: {error}");
    }
}

/// In HAVING and in ORDER BY expressions, the name of a GROUP BY column is the column, even if an
/// alias has it too. The reference names the column with its table.
#[test]
fn a_group_column_wins_over_an_alias_in_expressions() {
    let (mut db, _file) = open("shadowed");
    db.execute("DELETE FROM t WHERE a IS NULL").unwrap();
    // Each `#` before a name becomes `t.` in the reference.
    for query in [
        "SELECT a, 0 - a AS a, COUNT(*) FROM t GROUP BY a ORDER BY #a + 1",
        "SELECT a AS x, 0 - a AS a, COUNT(*) FROM t GROUP BY a ORDER BY -#a LIMIT 5",
        "SELECT a AS x, 0 - a AS a FROM t GROUP BY a HAVING #a > 20 ORDER BY x",
        "SELECT a AS x, COUNT(*) AS a FROM t GROUP BY a HAVING #a > 20 ORDER BY x",
        "SELECT a AS x, COUNT(*) AS A FROM t GROUP BY a HAVING #a + 0 > 20 ORDER BY x",
        "SELECT a AS id, COUNT(*) FROM t GROUP BY TIME_BUCKET(50, id), TIME_BUCKET(50, a), id, a HAVING TIME_BUCKET(50, #id) > 100 ORDER BY TIME_BUCKET(50, #id) DESC, t.id",
        "SELECT a AS x, COUNT(*) AS a FROM t GROUP BY a HAVING #a BETWEEN 5 AND 30 AND COUNT(*) > 2 ORDER BY #a * 2 DESC",
        "SELECT a AS x, COUNT(*) AS a FROM t GROUP BY x HAVING #a > 20 ORDER BY 0 - #a",
        "SELECT a, id AS b, b AS id FROM t GROUP BY a, id, b HAVING #id > 700 OR #b = 'b3' ORDER BY #id + #a",
        "SELECT b, SUM(r) AS b FROM t GROUP BY b HAVING #b > 'b3' ORDER BY CASE WHEN #b = 'b5' THEN 0 ELSE 1 END",
        "SELECT b AS y, MAX(id) AS b FROM t GROUP BY b HAVING #b <> 'b3' ORDER BY y",
        "SELECT TIME_BUCKET(50, id) AS w, a AS id, COUNT(*) FROM t GROUP BY w, a ORDER BY w + 0, a",
        "SELECT t.a AS x, COUNT(*) AS a FROM t JOIN u ON t.a = u.k GROUP BY t.a HAVING #a > 1 ORDER BY -#a",
    ] {
        for table in ["FROM t", "FROM (SELECT * FROM t) AS t"] {
            let sql = query.replace('#', "").replace("FROM t", table);
            same(&mut db, &sql, &[], &query.replace('#', "t.").replace("FROM t", table));
        }
    }
    // Without the column among the keys, the alias wins.
    for (sql, reference) in [
        ("SELECT b, MAX(a) AS a FROM t GROUP BY b HAVING a > 38 ORDER BY a + 1, b", "SELECT b, MAX(a) FROM t GROUP BY b HAVING MAX(a) > 38 ORDER BY MAX(a) + 1, b"),
        ("SELECT b, SUM(a) AS a FROM t GROUP BY b HAVING a > 900 ORDER BY 0 - a", "SELECT b, SUM(a) FROM t GROUP BY b HAVING SUM(a) > 900 ORDER BY 0 - SUM(a)"),
        ("SELECT COUNT(*) AS id FROM t HAVING id > 10", "SELECT COUNT(*) FROM t HAVING COUNT(*) > 10"),
    ] {
        same(&mut db, sql, &[], reference);
    }
}
