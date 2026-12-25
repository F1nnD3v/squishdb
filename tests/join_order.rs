//! Join order on keys with few distinct values (#73). The tables have the shape of TPC-H query 5.

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

const NATIONS: i64 = 5;
const SUPPLIERS: i64 = 100;
const CUSTOMERS: i64 = 1500;
const ORDERS: i64 = 2000;
const LINES: i64 = 8000;

const QUERY: &str = "SELECT COUNT(*) FROM customers c JOIN orders o ON c.id = o.cust
    JOIN lines l ON l.ord = o.id JOIN suppliers s ON l.supp = s.id AND c.nation = s.nation
    JOIN nations n ON s.nation = n.id WHERE n.name = 'n2'";

fn customer_of(order: i64) -> i64 {
    order * 7 % CUSTOMERS
}

fn supplier_of(line: i64) -> i64 {
    line * 13 % SUPPLIERS
}

/// The nation of a supplier or customer. It does not follow from the row order.
fn nation_of(id: i64) -> i64 {
    id / 3 % NATIONS
}

/// Returns the join order and the row counts of each join.
fn check(name: &str, id: &str, page_rows: usize) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!("squishdb_join_{name}_{page_rows}_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open_with_options(dir.join("join.sqdb"), DbOptions { page_rows, ..Default::default() }).unwrap();
    db.execute(&format!(
        "CREATE TABLE nations (id {id}, name TEXT);
         CREATE TABLE suppliers (id {id}, nation INTEGER);
         CREATE TABLE customers (id {id}, nation INTEGER);
         CREATE TABLE orders (id {id}, cust INTEGER);
         CREATE TABLE lines (ord INTEGER, supp INTEGER);"
    ))
    .unwrap();
    let mut insert = |table: &str, count: i64, row: &dyn Fn(i64) -> [Value; 2]| {
        let rows = (0..count).map(|i| row(i).to_vec()).collect();
        db.bulk_insert(table, rows).unwrap();
    };
    let int = Value::Integer;
    insert("nations", NATIONS, &|i| [int(i), Value::Text(format!("n{i}"))]);
    insert("suppliers", SUPPLIERS, &|i| [int(i), int(nation_of(i))]);
    insert("customers", CUSTOMERS, &|i| [int(i), int(nation_of(i))]);
    insert("orders", ORDERS, &|i| [int(i), int(customer_of(i))]);
    insert("lines", LINES, &|i| [int(i / 4), int(supplier_of(i))]);

    let expected = (0..LINES)
        .filter(|&l| nation_of(supplier_of(l)) == 2 && nation_of(customer_of(l / 4)) == 2)
        .count() as i64;
    match &db.execute(QUERY).unwrap()[0] {
        QueryResult::Rows { rows, .. } => {
            assert!(matches!(rows[0][0], Value::Integer(n) if n == expected), "{rows:?} is not {expected}")
        }
        other => panic!("unexpected result {other:?}"),
    }

    let plan = match &db.execute(&format!("EXPLAIN {QUERY}")).unwrap()[0] {
        QueryResult::Message(plan) => plan.clone(),
        other => panic!("unexpected result {other:?}"),
    };
    let largest: i64 = plan
        .split("left=")
        .skip(1)
        .map(|s| s.split(',').next().unwrap().parse().unwrap())
        .max()
        .unwrap();
    // Joining customers and suppliers on the nation alone gives 6,300 rows. The order through
    // `lines` keeps the 80 lines of each of the 21 suppliers, 1,680 rows.
    assert!(largest <= 1680, "{largest} intermediate rows in {plan}");
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
    plan.lines().filter(|line| line.contains("JOIN")).map(str::to_string).collect()
}

/// A table with several pages is read in two passes, which must not change the plan.
fn check_both(name: &str, id: &str) {
    assert_eq!(check(name, id, 16_384), check(name, id, 200));
}

#[test]
fn few_distinct_keys_do_not_multiply_the_rows() {
    check_both("plain", "INTEGER");
}

#[test]
fn few_distinct_keys_do_not_multiply_the_rows_with_primary_keys() {
    check_both("primary_key", "INTEGER PRIMARY KEY");
}
