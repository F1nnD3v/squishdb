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
        // A cached page has every column.
        cache_pages: 1,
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
    db.bulk_insert("tb", (0..190).map(b).collect()).unwrap();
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
    "{a} JOIN {b} ON a.id = b.id AND a.k = b.k",
    "{a} JOIN {b} ON a.v = b.only_b",
    "{a} JOIN {b} ON a.id = b.only_b AND a.late = 5",
    "{a} JOIN {b} ON b.v = a.k",
    "{a} JOIN {b} ON a.k = b.k AND a.pad = b.wide",
    "{a} JOIN {b} ON a.id = b.id AND b.id * 2 > 0",
    "{b} JOIN {a} ON a.id = b.id AND a.id < 9 AND a.k * a.k < 100 JOIN {c} ON c.k = a.k AND c.k < 5",
    "{a} LEFT JOIN {b} ON a.id = b.id AND b.wide LIKE '%w' AND b.k > 1",
    "{a} LEFT JOIN {b} ON a.k = b.k AND b.only_b IS NULL AND b.id * 2 > 0",
    "{a} LEFT JOIN {b} ON a.id = b.id AND only_b > 1 AND k = 3",
    "{a} LEFT JOIN {b} ON a.id = b.id AND only_b > 1 AND 1 = 0",
    "{b} LEFT JOIN {a} ON a.name = 'n1' AND b.id > 30",
    "{a} LEFT JOIN {b} ON b.v = '1'",
    "{a} LEFT JOIN {b} ON a.id = b.id AND b.k <> 2 JOIN {c} ON c.k = b.k AND c.label <> 'label 3' AND label > 'label 1'",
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
        "SELECT a.name, b.v FROM {a} LEFT JOIN {b} ON a.k = b.k AND b.id * 2 <> 4",
        "SELECT a.name, b.v FROM {a} LEFT JOIN {b} ON a.k = b.k AND b.id * 2 <> 4 AND b.k > 1",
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
    for join in JOINS.iter().filter(|join| !join.contains(" k = 3")) {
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
    // Only rows with a partner count, whether the filter or the join removes the others.
    let max = "SELECT MAX(big.body) FROM big JOIN small ON big.id";
    assert!(run(&mut db, &format!("{max} = small.id")).is_ok());
    assert!(run(&mut db, &format!("{max} >= small.id")).is_err());
}

/// Rows come in the order of the scan on the probe side, whichever rows the scan leaves out.
#[test]
fn a_join_keeps_the_scan_order() {
    let (mut db, _file) = open("order");
    db.execute(
        "CREATE TABLE big (id INTEGER, k INTEGER, r REAL, s TEXT, b BLOB);
         CREATE TABLE few (k INTEGER, name TEXT)",
    )
    .unwrap();
    let row = |i: i64| {
        let k = if i % 50 == 0 { Value::Null } else { Value::Integer(i * 7919 % 97) };
        vec![Value::Integer(i), k, Value::Real(i as f64 / 4.0), Value::Text(format!("s{}", i % 6)), Value::Blob(vec![i as u8])]
    };
    db.bulk_insert("big", (0..990).map(row).collect()).unwrap();
    db.execute("INSERT INTO big VALUES (990, 5, 1.0, 'hot', NULL), (991, 6, 1.0, 'hot', NULL)").unwrap();
    db.execute("DELETE FROM big WHERE id BETWEEN 100 AND 180; UPDATE big SET s = 'new' WHERE id = 300").unwrap();
    db.execute("INSERT INTO few VALUES (5, 'five'), (12, 'twelve'), (5, 'again'), (NULL, 'null'), (500, 'none')").unwrap();
    let all = run(&mut db, "SELECT * FROM big").unwrap().1;
    for (filter, keep) in [("", 0), (" AND big.id > 400", 401), (" AND big.id * 2 > 1000", 501)] {
        let mut want = Vec::new();
        for row in &all {
            let Value::Integer(id) = row[0] else { unreachable!() };
            let names: &[&str] = match row[1] {
                Value::Integer(5) => &["five", "again"],
                Value::Integer(12) => &["twelve"],
                _ => &[],
            };
            for name in names.iter().filter(|_| id >= keep) {
                want.push([&row[..], &[Value::Text(name.to_string())]].concat());
            }
        }
        assert!(want.len() > 10 && want.iter().any(|row| matches!(row[0], Value::Integer(990))));
        for from in ["big JOIN few", "few JOIN big"] {
            let sql = format!("SELECT big.*, few.name FROM {from} ON big.k = few.k{filter}");
            assert_eq!(format!("{:?}", run(&mut db, &sql).unwrap().1), format!("{want:?}"), "{sql}");
        }
    }
}

/// The scan of a join leaves out rows that the next join removes. The next join still hashes the
/// side that it would hash with all rows, so the order stays.
#[test]
fn the_next_join_keeps_the_order_of_the_rows() {
    let integer = |v: &Value| if let Value::Integer(i) = v { Some(*i) } else { None };
    for (unused, fewer) in [(40, 0), (400, 8)] {
        let (mut db, _file) = open(&format!("next_{unused}"));
        db.execute(
            "CREATE TABLE big (id INTEGER, pad TEXT, k INTEGER);
             CREATE TABLE few (k INTEGER, name TEXT);
             CREATE TABLE next (used INTEGER, tag TEXT, id REAL);
             INSERT INTO few VALUES (5, 'five'), (12, 'twelve'), (5, 'again'), (NULL, 'null')",
        )
        .unwrap();
        let null = |yes: bool, v: i64| if yes { Value::Null } else { Value::Integer(v) };
        let row = |i: i64| vec![null(i % 40 == 7, i), Value::Text(format!("p{i}")), null(i % 50 == 0, i * 7919 % 97)];
        db.bulk_insert("big", (0..990).map(row).collect()).unwrap();
        db.execute("INSERT INTO big VALUES (990, 'hot', 5), (991, 'hot', 5), (NULL, 'hot', 5)").unwrap();
        db.execute("DELETE FROM big WHERE id BETWEEN 100 AND 180").unwrap();
        let mut pairs = Vec::new();
        for row in run(&mut db, "SELECT * FROM big").unwrap().1 {
            let names: &[&str] = match row[2] {
                Value::Integer(5) => &["five", "again"],
                Value::Integer(12) => &["twelve"],
                _ => &[],
            };
            pairs.extend(names.iter().map(|name| (row.clone(), name.to_string())));
        }
        // Descending, so the order shows which side was hashed.
        let mut ids: Vec<i64> = pairs.iter().filter_map(|(row, _)| integer(&row[0])).collect();
        ids.dedup();
        ids.reverse();
        let mut next: Vec<(Option<i64>, i64)> = ids.iter().step_by(4).map(|&id| (Some(id), 1)).collect();
        next.extend([(None, 1), next[1]]);
        next.extend((next.len()..pairs.len() - fewer).map(|i| (Some(5000 + i as i64), 1)));
        let used = next.len();
        next.extend((0..unused).map(|i| (Some(ids[i % ids.len()]), 0)));
        let rows = next.iter().enumerate().map(|(i, (id, used))| {
            vec![Value::Integer(*used), Value::Text(format!("t{i}")), id.map_or(Value::Null, |id| Value::Real(id as f64))]
        });
        db.bulk_insert("next", rows.collect()).unwrap();

        let joined = |(row, name): &(Vec<Value>, String), i: usize| {
            let same = next[i].0.is_some() && next[i].0 == integer(&row[0]);
            same.then(|| [&row[..], &[Value::Text(name.clone()), Value::Text(format!("t{i}"))]].concat())
        };
        let by_pair: Vec<_> = pairs.iter().flat_map(|pair| (0..used).filter_map(|i| joined(pair, i))).collect();
        assert!(by_pair.len() > 5 && by_pair.len() * 2 < used, "{} of {used}", by_pair.len());
        // This removes some pairs, so the join with `next` hashes the pairs. It does so only if no
        // other row is counted.
        let few: Vec<_> = pairs.iter().filter(|(row, _)| integer(&row[0]).is_some_and(|id| id > 400)).collect();
        let by_next: Vec<_> = (0..used).flat_map(|i| few.iter().filter_map(move |pair| joined(pair, i))).collect();
        assert!(by_next.len() > 3 && few.len() < used && used <= pairs.len());
        for (more, want) in [("", &by_pair), (" AND big.id + few.k * 0 > 400", &by_next)] {
            for on in ["next.id = big.id", "big.id = next.id"] {
                let sql = format!(
                    "SELECT big.*, few.name, next.tag FROM few JOIN big ON big.k = few.k
                     JOIN next ON {on} WHERE next.used = 1{more}"
                );
                assert_eq!(format!("{:?}", run(&mut db, &sql).unwrap().1), format!("{want:?}"), "{sql}");
                let Some(QueryResult::Message(plan)) = db.execute(&format!("EXPLAIN {sql}")).unwrap().pop() else {
                    panic!("No plan for `{sql}`");
                };
                assert!(plan.contains(&format!("[few(4) -> big(914) -> next({used})]")), "{plan}");
            }
        }
    }
}

/// A join on several workers returns the rows and errors of a join on one, in the same order.
#[test]
fn the_number_of_workers_does_not_change_a_join() {
    let open = |workers: usize, memory_limit: Option<usize>| {
        let file = format!("squishdb_join_columns_workers_{workers}_{}_{}.sqdb", memory_limit.is_some(), std::process::id());
        let file = TempDb(std::env::temp_dir().join(file));
        let opts = DbOptions { page_rows: 256, parallel_workers: workers, memory_limit, ..Default::default() };
        let mut db = Database::open_with_options(&file.0, opts).unwrap();
        db.execute("CREATE TABLE a (id INTEGER, k INTEGER, big INTEGER); CREATE TABLE b (id INTEGER, k REAL, s TEXT)").unwrap();
        let null = |i: i64, v| if i % 31 == 0 { Value::Null } else { v };
        // Only the last part of `a` has a value that overflows.
        let big = |i: i64| if i == 5990 { i64::MAX } else { i };
        let a = |i: i64| vec![Value::Integer(i), null(i, Value::Integer(i * 7919 % 2003)), Value::Integer(big(i))];
        let b = |i: i64| vec![Value::Integer(i), null(i, Value::Real((i * 31 % 2503) as f64)), Value::Text(format!("s{}", i % 9))];
        db.bulk_insert("a", (0..6000).map(a).collect()).unwrap();
        db.bulk_insert("b", (0..5000).map(b).collect()).unwrap();
        db.execute("DELETE FROM a WHERE id BETWEEN 700 AND 900; INSERT INTO a VALUES (6000, 3, 1), (6001, 4, 1)").unwrap();
        (db, file)
    };
    let (mut one, _one) = open(1, None);
    let (mut many, _many) = open(4, None);
    let (mut filled, mut failed) = (0, 0);
    for join in ["a JOIN b ON a.k = b.k", "b JOIN a ON a.k = b.k AND a.id < 5995", "a LEFT JOIN b ON a.k = b.k", "b LEFT JOIN a ON a.k = b.k"] {
        for more in [
            "", " AND a.id + b.id > 3000", " AND a.big * 2 + b.id > 0", " AND a.big * 2 + b.id > 0 AND a.id <> 5990",
            " AND b.s < 's5' AND a.id * b.id > 90000",
        ] {
            for filter in ["", " WHERE a.id <> 5990", " WHERE b.id > 100"] {
                let sql = format!("SELECT a.id, a.k, b.id, b.s FROM {join}{more}{filter}");
                let (got, want) = (run(&mut many, &sql), run(&mut one, &sql));
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{sql}");
                match want {
                    Ok((_, rows)) => filled += usize::from(rows.len() > 2000),
                    Err(err) => {
                        assert!(err.contains("integer overflow"), "{sql}: {err}");
                        failed += 1;
                    }
                }
            }
        }
    }
    assert!(filled > 20 && failed > 3, "{filled} filled, {failed} failed");
    let (mut small, _small) = open(4, Some(2 << 20));
    let err = run(&mut small, "SELECT COUNT(*) FROM a JOIN b ON a.k = b.k JOIN a AS c ON c.k = b.k").unwrap_err();
    assert!(err.contains("memory_limit"), "{err}");
}

/// The join takes conditions for each side out of an `OR`. It does not look into a `CASE`.
#[test]
fn an_or_over_both_sides_keeps_its_rows() {
    let (mut db, _file) = open("or");
    tables(&mut db);
    let mut filled = 0;
    for (on, or) in [
        ("a.id = b.id", "(a.k = 3 AND b.v = '1') OR (b.v = '2' AND a.k > 6 AND a.id > b.k)"),
        ("a.k = b.k", "a.name = 'n1' OR (a.name = 'n2' AND b.only_b > 1) OR a.id < 9"),
        ("a.id = b.id", "a.k = 3 OR b.v = '1' OR b.k IS NULL"),
        ("a.k = b.k", "(late = 5 AND wide <> 'w') OR (late = 6 AND only_b = 1.5)"),
        ("a.k = b.k", "NOT (a.name = 'n1' OR b.v = '2')"),
        ("b.k = a.k AND a.id > b.id", "(a.k = 3 AND b.v = '1') OR (a.k = 4 AND b.v = '3' AND 1 = 1)"),
    ] {
        for from in ["ta AS a JOIN tb AS b", "tb AS b JOIN ta AS a", "tc AS c JOIN tb AS b ON b.k = c.k JOIN ta AS a"] {
            for filter in ["", " AND a.id > 100", " AND b.id < 9"] {
                let sql = |or: &str| format!("SELECT a.id, b.* FROM {from} ON {on} AND {or}{filter}");
                let got = run(&mut db, &sql(&format!("({or})"))).unwrap().1;
                let want = run(&mut db, &sql(&format!("CASE WHEN {or} THEN 1 ELSE 0 END = 1"))).unwrap().1;
                assert_eq!(format!("{got:?}"), format!("{want:?}"), "{}", sql(or));
                filled += usize::from(!got.is_empty());
            }
        }
    }
    assert!(filled > 35, "{filled}");
    // Row 1 of `tb` has the largest `id`, `k = 1` and `v = '1'`.
    for (or, fails) in [
        ("b.id * 2 > 60 OR b.id < 5", true),
        ("(b.id * 2 > 60 AND a.id > 5) OR (b.id < 5 AND a.k = 2)", true),
        ("(b.id * 2 > 60 AND b.v = '2') OR b.v = '3'", false),
        ("b.v = '1' OR b.id * 2 > 60", false),
    ] {
        let sql = format!("SELECT COUNT(*) FROM ta AS a JOIN tb AS b ON a.k = b.k AND ({or})");
        assert_eq!(run(&mut db, &sql).is_err(), fails, "{sql}");
    }
}

/// Groups by columns find their group by the first row of it. Groups by expressions keep a key.
#[test]
fn groups_by_columns_match_groups_by_expressions() {
    let (mut db, _file) = open("group_keys");
    tables(&mut db);
    let columns = ["a.v", "a.k", "b.v", "b.only_b", "a.raw", "b.id", "late", "a.name", "c.label"];
    let from = "FROM ta AS a JOIN tb AS b ON a.id = b.id LEFT JOIN tc AS c ON c.k = a.k";
    for (n, one) in columns.iter().enumerate() {
        for two in &columns[n..] {
            let sql = |wrap: &dyn Fn(&str) -> String| {
                format!("SELECT {one}, {two}, COUNT(*), SUM(b.k), MAX(a.pad) {from} GROUP BY {}, {}", wrap(one), wrap(two))
            };
            let got = run(&mut db, &sql(&|c| c.to_string())).unwrap().1;
            let want = run(&mut db, &sql(&|c| format!("CASE WHEN 1 = 1 THEN {c} END"))).unwrap().1;
            assert!(got.len() > 1 || n == 6, "{one}, {two}");
            assert_eq!(format!("{got:?}"), format!("{want:?}"), "{one}, {two}");
        }
    }
    // Numbers of both types are one group if they are equal. A text never equals a number.
    let mixed = "(SELECT CASE WHEN k < 3 THEN 1 WHEN k < 6 THEN 1.0 WHEN k < 9 THEN '1' END AS m,
        CASE WHEN name < 'n10' THEN 9223372036854775807 WHEN name < 'n12' THEN 9223372036854775806
        WHEN name < 'n4' THEN -9223372036854775807 - 1 WHEN name < 'n6' THEN 9223372036854775807.0
        END AS big FROM ta) AS s";
    for (keys, wrapped, groups) in [
        ("m", "CASE WHEN 1 = 1 THEN m END", 3),
        ("m, big", "m, CASE WHEN 1 = 1 THEN big END", 15),
    ] {
        let sql = |by: &str| format!("SELECT {keys}, COUNT(*) FROM {mixed} GROUP BY {by}");
        let got = run(&mut db, &sql(keys)).unwrap().1;
        assert_eq!(got.len(), groups, "{got:?}");
        assert_eq!(format!("{got:?}"), format!("{:?}", run(&mut db, &sql(wrapped)).unwrap().1));
    }
    let all = "SELECT COUNT(*) FROM ta AS a JOIN tb AS b ON a.id = b.id WHERE a.id < 0 GROUP BY a.k";
    assert!(run(&mut db, all).unwrap().1.is_empty());
    assert!(run(&mut db, "SELECT COUNT(*) FROM ta AS a JOIN tb AS b ON a.id = b.id GROUP BY k").is_err());
}

/// ON does not run for a row that WHERE removes, wherever the row comes from.
#[test]
fn a_left_join_does_not_fail_on_rows_that_where_removes() {
    let (mut db, _file) = open("left_join_where");
    for sql in [
        "CREATE TABLE a (id INTEGER, k INTEGER)",
        "CREATE TABLE b (k INTEGER, big INTEGER)",
        "CREATE TABLE d (id INTEGER, k INTEGER)",
        "INSERT INTO a VALUES (1, 1), (2, 2), (3, NULL)",
        "INSERT INTO b VALUES (1, 9223372036854775807), (2, 5)",
    ] {
        db.execute(sql).unwrap();
    }
    let on = "a.k = b.k AND b.big * 2 > 0";
    let derived = "(SELECT * FROM a) AS a";
    let kept = |id: i64, big: Value| Ok(vec![vec![Value::Integer(id), big]]);
    let overflow = Err("integer overflow");
    let ambiguous = Err("Ambiguous column 'id'");
    let two = format!("{derived} LEFT JOIN b AS c ON a.k = c.k LEFT JOIN b ON {on}");
    for (from, filter, want) in [
        (format!("a LEFT JOIN b ON {on}"), "a.id = 2", kept(2, Value::Integer(5))),
        (format!("{derived} LEFT JOIN b ON {on}"), "a.id = 2", kept(2, Value::Integer(5))),
        (format!("{derived} LEFT JOIN b ON {on}"), "a.id = 3", kept(3, Value::Null)),
        (format!("{derived} LEFT JOIN b ON {on}"), "id = 2 AND b.big = 5", kept(2, Value::Integer(5))),
        (format!("{derived} LEFT JOIN b ON {on}"), "a.id = 1", overflow.clone()),
        // This row is in the result without a partner if ON is false, so ON decides.
        (format!("{derived} LEFT JOIN b ON {on}"), "b.big = 5", overflow.clone()),
        (format!("{derived} LEFT JOIN b ON b.big * a.id * 2 > 0"), "a.id = 9", Ok(vec![])),
        (format!("a LEFT JOIN (SELECT * FROM b) AS b ON {on}"), "id = 2", kept(2, Value::Integer(5))),
        (two.clone(), "c.big = 5", kept(2, Value::Integer(5))),
        (two.clone(), "a.id + c.k = 4", kept(2, Value::Integer(5))),
        // The first condition fails for a row that the second one removes.
        (two, "c.big + 1 > 0 AND a.id = 2", kept(2, Value::Integer(5))),
        (format!("{derived} LEFT JOIN b ON {on} LEFT JOIN d ON d.k = a.k"), "id = 9", ambiguous.clone()),
        (format!("{derived} LEFT JOIN b ON a.k = b.k LEFT JOIN d ON d.k = a.k"), "id < 9", ambiguous.clone()),
        (format!("{derived} LEFT JOIN b ON a.k = b.k"), "a.id * 9223372036854775807 > 0 AND a.id < 3", overflow),
    ] {
        let sql = format!("SELECT a.id, b.big FROM {from} WHERE {filter}");
        let got = run(&mut db, &sql).map(|(_, rows)| rows);
        match (got, want) {
            (Ok(got), Ok(want)) => assert_eq!(format!("{got:?}"), format!("{want:?}"), "{sql}"),
            (Err(got), Err(want)) => assert!(got.to_string().contains(want), "{sql}: {got}"),
            (got, want) => panic!("{sql}: {got:?} instead of {want:?}"),
        }
    }
    let cte = "WITH w AS (SELECT * FROM a) SELECT w.id, b.big FROM w LEFT JOIN b
        ON w.k = b.k AND b.big * 2 > 0 WHERE w.id = 2";
    assert_eq!(format!("{:?}", run(&mut db, cte).unwrap().1), "[[Integer(2), Integer(5)]]");
}

/// A join reads its pages into buffers of the joins before it, also of one that failed.
#[test]
fn earlier_joins_do_not_change_a_join() {
    let queries = [
        "SELECT SUM(a.k), COUNT(a.id), MAX(a.name) FROM {a} JOIN {b} ON a.id = b.id",
        "SELECT b.v, COUNT(*), SUM(a.v) FROM {a} JOIN {b} ON a.k = b.k WHERE a.id > 20 GROUP BY b.v",
        "SELECT SUM(a.id), SUM(a.id + 9223372036854775807) FROM {a} JOIN {b} ON a.id = b.id",
        "SELECT COUNT(*), COUNT(b.only_b) FROM {a} JOIN {b} ON a.id = b.id AND a.k = b.k JOIN {c} ON a.k = c.k",
        "SELECT a.k, MIN(a.id), MAX(b.wide) FROM {a} LEFT JOIN {b} ON a.id = b.id WHERE a.id < 90 GROUP BY a.k",
    ];
    std::thread::scope(|scope| {
        for thread in 0..3 {
            scope.spawn(move || {
                let (mut db, _file) = open(&format!("earlier_{thread}"));
                tables(&mut db);
                for round in 0..8 {
                    let at = (round * (thread + 2) + round / 5) % queries.len();
                    for query in [queries[at], queries[(at + 2) % queries.len()], queries[at]] {
                        let fails = query.contains("9223372036854775807");
                        assert_eq!(check(&mut db, query).is_none(), fails, "{query}");
                    }
                }
            });
        }
    });
}
