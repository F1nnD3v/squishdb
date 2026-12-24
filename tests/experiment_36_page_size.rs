//! Experiment for issue #36: fixed page sizes against a byte-target rule.
//!
//! The rule lives only in this file. It picks a value for `DbOptions.page_rows`, so every
//! file here comes from the shipped writer. The decision and the measured numbers are in
//! `docs/experiments/36-page-size.md`. Reproduce them with:
//!
//! ```text
//! cargo test --release --test experiment_36_page_size -- --ignored --nocapture --test-threads=1
//! ```

use std::alloc::{GlobalAlloc, Layout, System};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Instant;

use squishdb::pax::{encode_pax_page, CompressionProfile};
use squishdb::types::{Row, Value};
use squishdb::{Database, DbOptions, QueryResult};

// ============================================================================
// Prototype rule
// ============================================================================

const MIN_ROWS: usize = 1_024;
const MAX_ROWS: usize = 65_536;
const SAMPLE_ROWS: usize = 1_024;

fn value_bytes(v: &Value) -> usize {
    match v {
        Value::Null => 0,
        Value::Integer(_) | Value::Real(_) => 8,
        Value::Text(s) => s.len(),
        Value::Blob(b) => b.len(),
    }
}

/// Rows per page for one `bulk_insert` batch. An explicit size always wins. Otherwise the rule
/// reads at most `SAMPLE_ROWS` evenly spaced rows and rounds down to a power of two.
fn pick_page_rows(explicit: Option<usize>, batch: &[Vec<Value>], target_bytes: usize) -> usize {
    if let Some(rows) = explicit {
        return rows;
    }
    let step = batch.len().div_ceil(SAMPLE_ROWS).max(1);
    let (mut rows, mut bytes) = (0usize, 0usize);
    for row in batch.iter().step_by(step) {
        rows += 1;
        bytes += row.iter().map(value_bytes).sum::<usize>();
    }
    let fit = (target_bytes * rows / bytes.max(1)).clamp(MIN_ROWS, MAX_ROWS);
    1 << fit.ilog2()
}

// ============================================================================
// Fixtures. Row `i` depends only on `i`, so every variant stores the same rows.
// ============================================================================

struct Fixture {
    name: &'static str,
    ddl: &'static str,
    /// Column that the indexed lookup returns.
    payload: &'static str,
    scan_narrow: &'static str,
    scan_payload: &'static str,
    row: fn(i64, i64) -> Vec<Value>,
    rows: i64,
}

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Unique, unordered integer for the secondary index.
fn scrambled(i: i64) -> i64 {
    (i * 40_503) & 0xF_FFFF
}

fn words(seed: u64, bytes: usize) -> String {
    const W: [&str; 32] = [
        "the", "order", "was", "shipped", "from", "warehouse", "and", "customer", "asked", "for",
        "refund", "because", "package", "arrived", "late", "with", "damage", "on", "label", "agent",
        "replied", "after", "review", "invoice", "sent", "again", "delivery", "to", "address",
        "confirmed", "by", "phone",
    ];
    let mut out = String::with_capacity(bytes + 12);
    let mut s = seed;
    while out.len() < bytes {
        s = mix(s);
        if s % 7 == 0 {
            out.push_str(&(s >> 48).to_string());
        } else {
            out.push_str(W[(s >> 40) as usize % 32]);
        }
        out.push(' ');
    }
    out
}

fn random_bytes(seed: u64, len: usize) -> Vec<u8> {
    (0..len.div_ceil(8) as u64)
        .flat_map(|j| mix(seed ^ (j << 32)).to_le_bytes())
        .take(len)
        .collect()
}

fn telemetry(i: i64, _: i64) -> Vec<Value> {
    let r = mix(i as u64);
    let device = i % 500;
    let temp = 1_500 + device * 3 + ((i / 500) % 90) + (r % 20) as i64;
    vec![
        Value::Integer(i),
        Value::Integer(1_700_000_000_000 + i * 1_000 + (r >> 8) as i64 % 50),
        Value::Integer(device),
        Value::Real(temp as f64 / 100.0),
        Value::Text(["ok", "ok", "ok", "ok", "ok", "ok", "warn", "error"][(r >> 20) as usize % 8].into()),
    ]
}

fn wide_text(i: i64, _: i64) -> Vec<Value> {
    let r = mix(i as u64 ^ 0xA5A5);
    vec![
        Value::Integer(i),
        Value::Integer(scrambled(i)),
        Value::Text(words(r, 60)),
        Value::Text(words(r ^ 1, 600 + (r % 700) as usize)),
    ]
}

/// 10% NULL, 89% up to 200 bytes, 1% between 8 and 64 KiB.
fn mixed_blobs(i: i64, _: i64) -> Vec<Value> {
    let r = mix(i as u64 ^ 0x5A5A);
    let blob = match r % 100 {
        0 => Value::Blob(random_bytes(r, 8_192 + (r >> 32) as usize % 57_344)),
        1..=10 => Value::Null,
        _ => Value::Blob(random_bytes(r, (r >> 32) as usize % 200)),
    };
    vec![
        Value::Integer(i),
        Value::Integer(scrambled(i)),
        Value::Text(["image", "json", "thumb"][(r >> 10) as usize % 3].into()),
        blob,
    ]
}

/// The first half has 8-byte notes, the second half notes near 1,500 bytes.
fn changing(i: i64, rows: i64) -> Vec<Value> {
    let r = mix(i as u64 ^ 0xC3C3);
    let len = if i < rows / 2 { 8 } else { 1_200 + (r % 600) as usize };
    vec![Value::Integer(i), Value::Integer(scrambled(i)), Value::Text(words(r, len))]
}

/// The 19 columns of the flights table in `tests/catalog_and_page_size.rs`, plus `id` and `k`.
fn flights(i: i64, rows: i64) -> Vec<Value> {
    let r = |n: u64, m: u64| (mix(i as u64 ^ (n << 40)) % m) as i64;
    let int = |cancelled: bool, v: i64| if cancelled { Value::Null } else { Value::Integer(v) };
    let real = |cancelled: bool, v: i64| if cancelled { Value::Null } else { Value::Real(v as f64) };
    let (month, day, hour) = (1 + i * 12 / rows, 1 + i * 365 / rows % 28, 5 + i % 19);
    let (minute, off) = (r(1, 60), r(2, 40) == 0);
    let airport = |n: i64| Value::Text(["EWR", "JFK", "LGA", "ATL", "ORD", "LAX", "BOS", "MCO"][n as usize].into());
    vec![
        Value::Integer(i),
        Value::Integer(scrambled(i)),
        Value::Integer(2013),
        Value::Integer(month),
        Value::Integer(day),
        int(off, (hour * 100 + minute + r(3, 45)) % 2_400),
        Value::Integer(hour * 100 + minute),
        real(off, r(4, 80) - 10),
        int(off, ((hour + 2) % 24) * 100 + r(5, 60)),
        Value::Integer(((hour + 2) % 24) * 100 + minute),
        real(off, r(6, 90) - 15),
        Value::Text(["UA", "B6", "EV", "DL", "AA", "MQ", "US", "9E"][r(7, 8) as usize].into()),
        Value::Integer(r(8, 5_000) + 1),
        if r(9, 100) == 0 { Value::Null } else { Value::Text(format!("N{:05}", 10_000 + r(10, 2_500))) },
        airport(r(11, 3)),
        airport(r(12, 8)),
        real(off, 40 + r(13, 300)),
        Value::Real((200 + r(14, 200) * 12) as f64),
        Value::Integer(hour),
        Value::Integer(minute),
        Value::Text(format!("2013-{month:02}-{day:02} {hour:02}:00:00")),
    ]
}

const FIXTURES: [Fixture; 5] = [
    Fixture {
        name: "narrow telemetry",
        ddl: "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, device INTEGER, temp REAL, status TEXT);",
        payload: "temp",
        scan_narrow: "SELECT SUM(k) FROM t;",
        scan_payload: "SELECT device, AVG(temp) FROM t GROUP BY device;",
        row: telemetry,
        rows: 262_144,
    },
    Fixture {
        name: "wide text",
        ddl: "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, title TEXT, body TEXT);",
        payload: "body",
        scan_narrow: "SELECT SUM(k) FROM t;",
        scan_payload: "SELECT COUNT(*) FROM t WHERE body LIKE '%refund 12%';",
        row: wide_text,
        rows: 131_072,
    },
    Fixture {
        name: "mixed blobs",
        ddl: "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, kind TEXT, data BLOB);",
        payload: "data",
        scan_narrow: "SELECT SUM(k) FROM t;",
        scan_payload: "SELECT COUNT(*) FROM t WHERE data IS NULL;",
        row: mixed_blobs,
        rows: 131_072,
    },
    Fixture {
        name: "changing widths",
        ddl: "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, note TEXT);",
        payload: "note",
        scan_narrow: "SELECT SUM(k) FROM t;",
        scan_payload: "SELECT COUNT(*) FROM t WHERE note LIKE '%refund 12%';",
        row: changing,
        rows: 131_072,
    },
    Fixture {
        name: "flights, 21 columns",
        ddl: "CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, year INTEGER, month INTEGER, day INTEGER,
              dep_time INTEGER, sched_dep_time INTEGER, dep_delay REAL, arr_time INTEGER,
              sched_arr_time INTEGER, arr_delay REAL, carrier TEXT, flight INTEGER, tailnum TEXT,
              origin TEXT, dest TEXT, air_time REAL, distance REAL, hour INTEGER, minute INTEGER,
              time_hour TEXT);",
        payload: "tailnum",
        scan_narrow: "SELECT SUM(k) FROM t;",
        scan_payload: "SELECT carrier, AVG(arr_delay) FROM t GROUP BY carrier;",
        row: flights,
        rows: 262_144,
    },
];

// ============================================================================
// Helpers
// ============================================================================

/// Own temporary directory, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Relaxed);
        let dir = std::env::temp_dir().join(format!("squishdb_exp36_{}_{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path, page_rows: usize) -> Database {
    let options = DbOptions { page_rows, parallel_workers: 1, ..DbOptions::default() };
    Database::open_with_options(path, options).unwrap()
}

fn open_cold(path: &Path) -> Database {
    let mut db = Database::open_readonly(path).unwrap();
    db.set_parallel_workers(1);
    db
}

fn query(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } => rows,
        other => panic!("{sql}: {other:?}"),
    }
}

fn affected(db: &mut Database, sql: &str) -> usize {
    match db.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Affected(n) => n,
        other => panic!("{sql}: {other:?}"),
    }
}

/// Every row in primary key order. `Debug` of an `f64` round-trips the finite values used here.
fn dump(db: &mut Database, table: &str) -> Vec<String> {
    let mut rows = db.scan_all(table).unwrap();
    rows.sort_by_key(|r| r.rowid);
    rows.iter().map(|r| format!("{} {:?}", r.rowid, r.values)).collect()
}

fn page_count(db: &Database) -> usize {
    db.stats().unwrap().tables[0].page_count
}

/// Loads `rows` in batches and asks `size` for the page size of each batch.
/// Returns the sizes in load order.
fn load(
    path: &Path,
    fx: &Fixture,
    rows: i64,
    batch_rows: i64,
    size: &dyn Fn(&[Vec<Value>]) -> usize,
) -> Vec<usize> {
    let mut sizes = Vec::new();
    let mut db: Option<Database> = None;
    for start in (0..rows).step_by(batch_rows as usize) {
        let batch: Vec<_> =
            (start..(start + batch_rows).min(rows)).map(|i| (fx.row)(i, rows)).collect();
        let page_rows = size(&batch);
        if sizes.last() != Some(&page_rows) {
            drop(db.take()); // Checkpoints and releases the lock.
            let mut next = open(path, page_rows);
            if sizes.is_empty() {
                next.execute(fx.ddl).unwrap();
            }
            db = Some(next);
        }
        sizes.push(page_rows);
        db.as_mut().unwrap().bulk_insert("t", batch).unwrap();
    }
    db.unwrap().checkpoint().unwrap();
    sizes
}

// ============================================================================
// Correctness
// ============================================================================

#[test]
fn rule_is_deterministic_bounded_and_overridable() {
    const MIB: usize = 1 << 20;
    let batch = |fx: &Fixture, from: i64| -> Vec<Vec<Value>> {
        (from..from + 8_192).map(|i| (fx.row)(i, 16_384)).collect()
    };
    let [telemetry, wide, blobs, changing, _] = &FIXTURES;
    for (rows, at_1m, at_4m) in [
        (batch(telemetry, 0), 16_384, 65_536),
        (batch(wide, 0), 1_024, 2_048),
        (batch(blobs, 0), 2_048, 8_192),
        (batch(changing, 0), 32_768, 65_536),
        (batch(changing, 8_192), 1_024, 2_048),
    ] {
        for _ in 0..2 {
            assert_eq!(pick_page_rows(None, &rows, MIB), at_1m);
            assert_eq!(pick_page_rows(None, &rows, 4 * MIB), at_4m);
        }
        assert_eq!(pick_page_rows(Some(7), &rows, MIB), 7, "an explicit size wins");
    }

    // Bounds: empty rows and huge rows.
    assert_eq!(pick_page_rows(None, &[], MIB), MIN_ROWS);
    assert_eq!(pick_page_rows(None, &vec![vec![Value::Null]; 9], MIB), MAX_ROWS);
    assert_eq!(pick_page_rows(None, &[vec![Value::Blob(vec![0; 9 * MIB])]], MIB), MIN_ROWS);

    // The bounded sample does not see a large BLOB between two sampled rows.
    let mut rows = batch(telemetry, 0);
    rows[1][4] = Value::Blob(vec![0; 64 * MIB]);
    assert_eq!(pick_page_rows(None, &rows, MIB), 16_384);
}

/// The same batches give the same page sizes and the same file bytes.
#[test]
fn rule_writes_identical_files_for_identical_input() {
    let dir = Dir::new();
    for fx in &FIXTURES {
        let build = |name: &str| {
            let path = dir.file(name);
            let _ = std::fs::remove_file(&path);
            let sizes = load(&path, fx, 6_000, 3_000, &|b| pick_page_rows(None, b, 1 << 20));
            (sizes, std::fs::read(&path).unwrap())
        };
        assert!(build("a.sqdb") == build("b.sqdb"), "{}", fx.name);
    }
}

/// One file with pages of several sizes behaves like a plain list of rows.
#[test]
fn mixed_page_sizes_survive_writes_rollback_reopen_and_vacuum() {
    const ROWS: i64 = 6_000;
    for fx in &FIXTURES {
        let dir = Dir::new();
        let path = dir.file("t.sqdb");
        let next = std::cell::Cell::new(0);
        let sizes = load(&path, fx, ROWS, 2_000, &|_| {
            next.set(next.get() + 1);
            [500, 2_000, 125][next.get() - 1]
        });
        assert_eq!(sizes, [500, 2_000, 125]);

        let mut want: Vec<Vec<Value>> = (0..ROWS).map(|i| (fx.row)(i, ROWS)).collect();
        let lines = |rows: &[Vec<Value>]| -> Vec<String> {
            rows.iter()
                .map(|r| match r[0] {
                    Value::Integer(id) => format!("{id} {r:?}"),
                    _ => unreachable!(),
                })
                .collect()
        };

        let mut db = open(&path, 1_000);
        assert_eq!(page_count(&db), 4 + 1 + 16, "{}", fx.name);
        assert_eq!(dump(&mut db, "t"), lines(&want));

        // Rollback spans pages of all three sizes.
        db.execute("BEGIN;").unwrap();
        assert_eq!(affected(&mut db, "DELETE FROM t WHERE id BETWEEN 400 AND 4500;"), 4_101);
        assert_eq!(affected(&mut db, "UPDATE t SET k = -1 WHERE id > 5000;"), 999);
        db.execute("ROLLBACK;").unwrap();
        assert_eq!(dump(&mut db, "t"), lines(&want));

        db.execute("CREATE INDEX t_k ON t (k);").unwrap();
        assert_eq!(affected(&mut db, "DELETE FROM t WHERE id BETWEEN 1900 AND 2100;"), 201);
        assert_eq!(affected(&mut db, "DELETE FROM t WHERE id BETWEEN 4000 AND 4124;"), 125);
        assert_eq!(affected(&mut db, "UPDATE t SET k = 7000000 + id WHERE id IN (1, 3000, 5999);"), 3);
        for id in [1usize, 3_000, 5_999] {
            want[id][1] = Value::Integer(7_000_000 + id as i64);
        }
        want.retain(|r| !matches!(r[0], Value::Integer(i) if (1_900..=2_100).contains(&i) || (4_000..=4_124).contains(&i)));

        // Drop replays from the WAL, checkpoints, and reopens with another size each time.
        for page_rows in [64, 5_000] {
            drop(db);
            db = open(&path, page_rows);
            assert_eq!(dump(&mut db, "t"), lines(&want), "{} at {page_rows}", fx.name);
            db.checkpoint().unwrap();
            let hit = query(&mut db, "SELECT id FROM t WHERE k = 7003000;");
            assert!(hit.len() == 1 && hit[0][0].exact_eq(&Value::Integer(3_000)));
        }

        // VACUUM uses the size of the current open for the whole table, whatever wrote it.
        db.vacuum().unwrap();
        assert_eq!(page_count(&db), want.len().div_ceil(5_000));
        drop(db);
        let mut db = open(&path, 700);
        db.vacuum().unwrap();
        assert_eq!(page_count(&db), want.len().div_ceil(700));
        assert_eq!(dump(&mut db, "t"), lines(&want));
        assert_eq!(query(&mut db, "SELECT id FROM t WHERE k = 7000001;").len(), 1);
    }
}

/// Files from released versions accept appends, deletes and VACUUM at any page size.
#[test]
fn released_files_accept_other_page_sizes() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format");
    for name in [
        "v0.4.0-alpha.1-wal",
        "v0.5.0-alpha.1-wal",
        "v0.5.0-alpha.2-wal",
        "v0.5.0-alpha.3-wal",
        "v0.5.0-alpha.3-page64",
    ] {
        for page_rows in [3, 65_536] {
            let dir = Dir::new();
            let path = dir.file("t.sqdb");
            std::fs::copy(fixtures.join(format!("{name}.sqdb")), &path).unwrap();
            if name.ends_with("-wal") {
                std::fs::copy(fixtures.join(format!("{name}.sqdb-wal")), dir.file("t.sqdb-wal")).unwrap();
            }

            let mut db = open(&path, page_rows);
            let mut want = dump(&mut db, "events");
            assert!(want.len() > 30, "{name}: {} rows", want.len());
            let last = db.scan_all("events").unwrap().into_iter().max_by_key(|r| r.rowid).unwrap();
            let copy: Vec<Vec<Value>> = (1..=10)
                .map(|n| {
                    let mut values = last.values.clone();
                    values[0] = Value::Integer(last.rowid + n);
                    values
                })
                .collect();
            for values in &copy {
                let Value::Integer(id) = values[0] else { unreachable!() };
                want.push(format!("{id} {values:?}"));
            }
            db.insert_batch("events", copy).unwrap();
            let gone = want.remove(0);
            let id = gone.split(' ').next().unwrap();
            assert_eq!(affected(&mut db, &format!("DELETE FROM events WHERE id = {id};")), 1);
            drop(db);

            let mut db = open(&path, page_rows);
            assert_eq!(dump(&mut db, "events"), want, "{name} at {page_rows}");
            db.vacuum().unwrap();
            drop(db);
            let mut db = open_cold(&path);
            assert_eq!(dump(&mut db, "events"), want, "{name} at {page_rows} after VACUUM");
            let events = db.stats().unwrap().tables.into_iter().find(|t| t.name == "events").unwrap();
            assert_eq!(events.page_count, want.len().div_ceil(page_rows));
        }
    }
}

// ============================================================================
// Measurement
// ============================================================================

/// Counts live heap bytes, so peak decode memory does not depend on the load of the machine.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to `System` with the caller's arguments.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            PEAK.fetch_max(LIVE.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), Relaxed);
        System.dealloc(p, l)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

#[derive(Default, Clone)]
struct Samples {
    ms: Vec<f64>,
    peak: usize,
}

/// Runs `f` and records the time and the heap growth above the level at the start.
fn timed<T>(out: &mut Samples, f: impl FnOnce() -> T) -> T {
    let base = LIVE.load(Relaxed);
    PEAK.store(base, Relaxed);
    let t = Instant::now();
    let r = f();
    out.ms.push(t.elapsed().as_secs_f64() * 1e3);
    out.peak = out.peak.max(PEAK.load(Relaxed).saturating_sub(base));
    r
}

fn median(v: &[f64]) -> f64 {
    let mut v = v.to_vec();
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

/// Median, minimum and maximum of the per-round ratio to `base`.
fn ratio(v: &[f64], base: &[f64]) -> String {
    let r: Vec<f64> = v.iter().zip(base).map(|(a, b)| a / b).collect();
    let (lo, hi) = r.iter().fold((f64::MAX, 0f64), |(lo, hi), &x| (lo.min(x), hi.max(x)));
    format!("{:.2}x ({:.2}-{:.2})", median(&r), lo, hi)
}

const ROUNDS: usize = 7;
const FIXED: [usize; 3] = [4_096, 16_384, 65_536];
const OPS: [&str; 8] = [
    "scan narrow", "scan payload", "range 1000", "point pk", "point index",
    "update", "checkpoint", "encode",
];

#[test]
#[ignore = "measurement, run in release mode"]
fn measure_page_sizes() {
    const BATCH: i64 = 65_536;
    const MB: f64 = 1e6;
    for fx in &FIXTURES {
        let dir = Dir::new();
        let full: Vec<Vec<Value>> = (0..BATCH).map(|i| (fx.row)(i, fx.rows)).collect();
        let avg = full.iter().flatten().map(value_bytes).sum::<usize>() as f64 / full.len() as f64;
        println!("\n## {}: {} rows, {:.0} value bytes per row in the first batch", fx.name, fx.rows, avg);

        // Build one file per distinct choice.
        let mut names: Vec<String> = Vec::new();
        let mut picks: Vec<Vec<usize>> = Vec::new();
        let mut paths = Vec::new();
        for v in 0..5 {
            let path = dir.file(&format!("{v}.sqdb"));
            let sizes = match v {
                0..=2 => load(&path, fx, fx.rows, BATCH, &|_| FIXED[v]),
                _ => load(&path, fx, fx.rows, BATCH, &|b| pick_page_rows(None, b, [1 << 20, 4 << 20][v - 3])),
            };
            let label = ["4096", "16384", "65536", "rule 1 MiB", "rule 4 MiB"][v];
            if let Some(same) = picks.iter().position(|p| *p == sizes) {
                println!("{label}: picks {sizes:?}, same file as {}", names[same]);
                std::fs::remove_file(&path).unwrap();
                continue;
            }
            println!("{label}: pages of {sizes:?} rows per batch");
            names.push(label.into());
            picks.push(sizes);
            paths.push(path);
        }

        println!("| Variant | Pages | File bytes | vs 16384 | Catalog bytes | Catalog share |");
        println!("|---|---|---|---|---|---|");
        let stats: Vec<_> = paths.iter().map(|p| open_cold(p).stats().unwrap()).collect();
        for (name, s) in names.iter().zip(&stats) {
            println!(
                "| {name} | {} | {} | {:+.2}% | {} | {:.3}% |",
                s.tables[0].page_count,
                s.db_file_bytes,
                (s.db_file_bytes as f64 / stats[1].db_file_bytes as f64 - 1.0) * 100.0,
                s.catalog_stored_bytes,
                s.catalog_stored_bytes as f64 / s.db_file_bytes as f64 * 100.0
            );
        }

        // Updates run on copies. The index is added after the size report.
        let copies: Vec<PathBuf> = (0..paths.len()).map(|v| dir.file(&format!("u{v}.sqdb"))).collect();
        for v in 0..paths.len() {
            std::fs::copy(&paths[v], &copies[v]).unwrap();
            let mut db = open(&paths[v], *picks[v].last().unwrap());
            db.execute("CREATE INDEX t_k ON t (k);").unwrap();
            db.checkpoint().unwrap();
        }

        let schema = open_cold(&paths[0]).table_schema("t").unwrap().clone();
        let encode_rows: Vec<Row> = full
            .into_iter()
            .take(BATCH as usize)
            .enumerate()
            .map(|(i, values)| Row { rowid: i as i64, values })
            .collect();

        let mut res = vec![vec![Samples::default(); OPS.len()]; paths.len()];
        let mut growth = vec![Vec::new(); paths.len()];
        for round in 0..ROUNDS {
            // Keys of one round are the same for every variant and spread over the table.
            let id = (mix(round as u64) % (fx.rows as u64 - 2_000)) as i64;
            let key = match (fx.row)(id, fx.rows)[1] {
                Value::Integer(k) => k,
                _ => unreachable!(),
            };
            let mut answers: Vec<String> = Vec::new();
            for step in 0..paths.len() {
                let v = (step + round) % paths.len();
                let queries = [
                    (fx.scan_narrow.to_string(), None),
                    (fx.scan_payload.to_string(), None),
                    (format!("SELECT * FROM t WHERE id BETWEEN {id} AND {};", id + 999), Some(1_000)),
                    (format!("SELECT * FROM t WHERE id = {id};"), Some(1)),
                    (format!("SELECT {} FROM t WHERE k = {key};", fx.payload), Some(1)),
                ];
                let mut answer = String::new();
                for (op, (sql, want_rows)) in queries.iter().enumerate() {
                    let mut db = open_cold(&paths[v]);
                    let mut rows = timed(&mut res[v][op], || query(&mut db, sql));
                    assert!(want_rows.unwrap_or(rows.len()) == rows.len(), "{sql}: {} rows", rows.len());
                    rows.sort_by_key(|r| format!("{:?}", r[0]));
                    // AVG adds in page order, so compare it rounded.
                    if op == 1 {
                        for x in rows.iter_mut().flatten() {
                            if let Value::Real(r) = x {
                                *r = (*r * 1e6).round();
                            }
                        }
                    }
                    answer += &format!("{rows:?}");
                }
                answers.push(answer);

                let mut db = open(&copies[v], *picks[v].last().unwrap());
                let before = std::fs::metadata(&copies[v]).unwrap().len();
                let sql = format!("UPDATE t SET k = {} WHERE id = {id};", -1 - round as i64);
                assert_eq!(timed(&mut res[v][5], || affected(&mut db, &sql)), 1);
                timed(&mut res[v][6], || db.checkpoint().unwrap());
                growth[v].push((std::fs::metadata(&copies[v]).unwrap().len() - before) as f64);
                drop(db);

                if round < 3 {
                    timed(&mut res[v][7], || {
                        for chunk in encode_rows.chunks(picks[v][0]) {
                            encode_pax_page(&schema, chunk, CompressionProfile::Balanced).unwrap();
                        }
                    });
                }
            }
            assert!(answers.iter().all(|a| *a == answers[0]), "variants disagree");
        }

        println!("\nTime as a ratio to 16384, median (min-max). The 16384 column is the median in ms.");
        println!("| Operation | 16384 | {} |", names.iter().enumerate().filter(|n| n.0 != 1).map(|n| n.1.as_str()).collect::<Vec<_>>().join(" | "));
        println!("|---|---|{}", "---|".repeat(names.len() - 1));
        for (op, name) in OPS.iter().enumerate() {
            let base = &res[1][op].ms;
            let cells: Vec<String> = (0..names.len()).filter(|&v| v != 1).map(|v| ratio(&res[v][op].ms, base)).collect();
            println!("| {name} | {:.2} ms | {} |", median(base), cells.join(" | "));
        }
        println!("\nPeak heap growth in MB, and median bytes appended by one update and checkpoint.");
        println!("| Variant | {} | Bytes appended |", OPS[..7].join(" | "));
        println!("|---|{}", "---|".repeat(8));
        for (v, name) in names.iter().enumerate() {
            let cells: Vec<String> = res[v][..7].iter().map(|s| format!("{:.2}", s.peak as f64 / MB)).collect();
            println!("| {name} | {} | {:.0} |", cells.join(" | "), median(&growth[v]));
        }
    }
}

/// Numbers for the audit of code that assumes one global row count.
#[test]
#[ignore = "measurement, run in release mode"]
fn measure_row_count_assumptions() {
    println!("\n| page_rows | INSERT pages of 262,144 rows | Unique TEXT: pages read by '=' | Bytes appended for 1 row on a tail of half a page |");
    println!("|---|---|---|---|");
    for page_rows in FIXED {
        let dir = Dir::new();

        // Logged inserts checkpoint at auto_checkpoint_rows, which does not follow page_rows.
        let path = dir.file("insert.sqdb");
        let mut db = open(&path, page_rows);
        db.execute(FIXTURES[0].ddl).unwrap();
        for start in (0..262_144i64).step_by(1_024) {
            let batch = (start..start + 1_024).map(|i| telemetry(i, 0)).collect();
            db.insert_batch("t", batch).unwrap();
        }
        db.checkpoint().unwrap();
        let inserted = page_count(&db);
        drop(db);

        // The Bloom filter needs 2 bits per distinct value and stops at 8,192 bytes.
        let path = dir.file("bloom.sqdb");
        let mut db = open(&path, page_rows);
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, code TEXT);").unwrap();
        let code = |i: i64| format!("{:016x}", mix(i as u64));
        for start in (0..262_144i64).step_by(65_536) {
            let batch = (start..start + 65_536)
                .map(|i| vec![Value::Integer(i), Value::Text(code(i))])
                .collect();
            db.bulk_insert("t", batch).unwrap();
        }
        db.checkpoint().unwrap();
        let (mut read, mut total) = (0, 0);
        for i in 0..20 {
            let sql = format!("EXPLAIN SELECT id FROM t WHERE code = '{}';", code(i * 13_007));
            let plan = match db.execute(&sql).unwrap().pop().unwrap() {
                QueryResult::Message(m) => m,
                other => panic!("{other:?}"),
            };
            let scanned = plan.split("scanned=").nth(1).unwrap();
            let digits: String = scanned.chars().take_while(char::is_ascii_digit).collect();
            read += digits.parse::<usize>().unwrap();
            total += page_count(&db);
        }
        drop(db);

        // A checkpoint rewrites the last page while it holds fewer than page_rows / 2 rows.
        let path = dir.file("tail.sqdb");
        let mut db = open(&path, page_rows);
        db.execute(FIXTURES[1].ddl).unwrap();
        let tail = page_rows as i64 / 2 - 1;
        db.bulk_insert("t", (0..tail).map(|i| wide_text(i, 0)).collect()).unwrap();
        db.checkpoint().unwrap();
        let before = std::fs::metadata(&path).unwrap().len();
        db.insert_row("t", wide_text(tail, 0)).unwrap();
        db.checkpoint().unwrap();
        let appended = std::fs::metadata(&path).unwrap().len() - before;

        println!("| {page_rows} | {inserted} | {read} of {total} | {appended} |");
    }
}
