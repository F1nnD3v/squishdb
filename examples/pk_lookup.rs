//! Reads the same columns by primary key and by index, on a cold and a warm cache.
//!
//! Run with `cargo run --release --example pk_lookup`. An argument such as `21` keeps only the
//! tables whose name contains it.
//! A cold lookup is the first query after opening the file. The operating system still caches
//! the file. The loops run on one connection, so they measure the page and column caches.

use std::path::Path;
use std::time::Instant;

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

const ROWS: i64 = 262_144;
const ROUNDS: usize = 5;

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Unique, unordered integer for the secondary index.
fn scrambled(id: i64) -> i64 {
    (id * 40_503) & 0xF_FFFF
}

struct Table {
    name: &'static str,
    /// Columns after `id`, `k`, `device` and `temp`. Every second one is text.
    extra: i64,
    page_rows: usize,
    clustered: bool,
    /// Lookups in the loop over the whole table.
    loops: u64,
}

const TABLES: [Table; 8] = [
    Table { name: "5 columns, 16 pages", extra: 1, page_rows: 16_384, clustered: false, loops: 200 },
    Table { name: "5 columns, 128 pages", extra: 1, page_rows: 2_048, clustered: false, loops: 200 },
    Table { name: "21 columns, 16 pages", extra: 17, page_rows: 16_384, clustered: false, loops: 200 },
    Table { name: "21 columns, 128 pages", extra: 17, page_rows: 2_048, clustered: false, loops: 200 },
    // The row cache holds these two tables. The column cache does not hold all their columns.
    Table { name: "21 columns, 32 pages", extra: 17, page_rows: 8_192, clustered: false, loops: 1_000 },
    Table { name: "21 columns, 64 pages", extra: 17, page_rows: 4_096, clustered: false, loops: 1_000 },
    Table { name: "5 columns, 64 clustered pages", extra: 1, page_rows: 4_096, clustered: true, loops: 200 },
    Table { name: "5 columns, 1024 clustered pages", extra: 1, page_rows: 256, clustered: true, loops: 200 },
];

fn open(path: &Path, t: &Table) -> Database {
    let opts = DbOptions { page_rows: t.page_rows, ..DbOptions::default() };
    Database::open_with_options(path, opts).unwrap()
}

fn build(path: &Path, t: &Table) {
    let mut ddl = String::from("CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, device INTEGER, temp REAL");
    for c in 0..t.extra {
        ddl.push_str(&format!(", c{c} {}", if c % 2 == 0 { "TEXT" } else { "INTEGER" }));
    }
    ddl.push_str(if t.clustered { ") CLUSTER BY (device);" } else { ");" });
    let mut db = open(path, t);
    db.execute(&ddl).unwrap();
    let rows = (0..ROWS).map(|i| {
        let r = mix(i as u64);
        let mut row = vec![
            Value::Integer(i),
            Value::Integer(scrambled(i)),
            Value::Integer((r % 500) as i64),
            Value::Real((r >> 16) as i64 as f64 % 4_000.0 / 100.0),
        ];
        for c in 0..t.extra {
            let v = mix(r ^ c as u64) % 3_000;
            row.push(if c % 2 == 0 { Value::Text(format!("value {v}")) } else { Value::Integer(v as i64) });
        }
        row
    });
    db.bulk_insert("t", rows.collect()).unwrap();
    db.checkpoint().unwrap();
    db.execute("CREATE UNIQUE INDEX ix_k ON t (k);").unwrap();
    db.checkpoint().unwrap();
}

/// Runs one lookup and returns its time in microseconds.
fn lookup(db: &mut Database, cols: &str, by_index: bool, id: i64) -> f64 {
    let sql = if by_index {
        format!("SELECT {cols} FROM t WHERE k = {};", scrambled(id))
    } else {
        format!("SELECT {cols} FROM t WHERE id = {id};")
    };
    let t0 = Instant::now();
    let res = db.execute(&sql).unwrap();
    let us = t0.elapsed().as_secs_f64() * 1e6;
    match &res[..] {
        [QueryResult::Rows { rows, .. }] => assert_eq!(rows.len(), 1, "{sql}"),
        _ => panic!("{sql}"),
    }
    us
}

fn cell(mut us: Vec<f64>) -> String {
    us.sort_by(f64::total_cmp);
    format!("{:.1} ({:.1}-{:.1})", us[us.len() / 2], us[0], us[us.len() - 1])
}

fn main() {
    let dir = std::env::temp_dir().join(format!("squishdb_pk_lookup_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    println!("Microseconds per lookup, median (minimum-maximum) of {ROUNDS} rounds.\n");
    println!("| Table | Columns | Key | Cold | Warm, same row | Loop, one page | Loop, whole table |");
    println!("|---|---|---|---:|---:|---:|---:|");
    let filter = std::env::args().nth(1).unwrap_or_default();
    for (n, t) in TABLES.iter().enumerate().filter(|(_, t)| t.name.contains(&filter)) {
        let path = dir.join(format!("{n}.sqdb"));
        build(&path, t);
        for cols in ["temp", "*"] {
            let mut times = vec![vec![Vec::new(); 4]; 2];
            for round in 0..ROUNDS {
                for by_index in [false, true] {
                    let out = &mut times[by_index as usize];
                    let id = mix(round as u64) as i64 & (ROWS - 1);
                    let mut db = open(&path, t);
                    out[0].push(lookup(&mut db, cols, by_index, id));
                    out[1].push((0..20).map(|_| lookup(&mut db, cols, by_index, id)).sum::<f64>() / 20.0);
                    drop(db);
                    // Both loops start cold, so they include the reads that fill the caches.
                    for (slot, span, count) in [(2, t.page_rows as i64, 100), (3, ROWS, t.loops)] {
                        let mut db = open(&path, t);
                        let first = id / span * span;
                        let total: f64 = (0..count)
                            .map(|i| lookup(&mut db, cols, by_index, first + (mix(i ^ id as u64) as i64 & (span - 1))))
                            .sum();
                        out[slot].push(total / count as f64);
                    }
                }
            }
            for (key, out) in ["id", "index"].iter().zip(times) {
                let cells: Vec<String> = out.into_iter().map(cell).collect();
                println!("| {} | `{cols}` | {key} | {} |", t.name, cells.join(" | "));
            }
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}
