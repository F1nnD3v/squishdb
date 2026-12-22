//! Peak heap bytes per operation, counted by the allocator. One worker thread and a fixed input
//! make the numbers repeatable, so this runs in CI without wall times or process sizes.
//!
//! The file holds a single test, because every allocation of the process counts.

use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Write;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use squishdb::types::{Error, Value};
use squishdb::{export_csv, import_csv, CsvOptions, Database, DbOptions};

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The hash table Brotli allocates at quality 6 for inputs of up to 64 KiB, whatever their size.
/// Every checkpoint compresses the page directory that way, so the table is a fixed cost and
/// stays out of the count. A buffer that doubles up to this size still fails at 16 MiB.
const BROTLI_TABLE: usize = 32 << 20;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if layout.size() == BROTLI_TABLE {
            return System.alloc(layout);
        }
        PEAK.fetch_max(LIVE.fetch_add(layout.size(), Relaxed) + layout.size(), Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() != BROTLI_TABLE {
            LIVE.fetch_sub(layout.size(), Relaxed);
        }
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Runs `f` and returns its result and the most heap bytes it added.
fn peak<T>(f: impl FnOnce() -> T) -> (T, usize) {
    let before = LIVE.load(Relaxed);
    PEAK.store(before, Relaxed);
    let res = f();
    (res, PEAK.load(Relaxed) - before)
}

const LIMIT: usize = 4 << 20;

/// (name, rows, text bytes per row). Both inputs decode to several times the limit.
const SHAPES: [(&str, i64, usize); 2] = [("narrow", 200_000, 8), ("wide", 1_200, 20_000)];

const QUERIES: &[&str] = &[
    "SELECT COUNT(*) FROM t WHERE ts < 0",
    "SELECT k, COUNT(*), MAX(v) FROM t GROUP BY k",
    "SELECT pad, COUNT(*) FROM t GROUP BY pad",
    "SELECT k, COUNT(DISTINCT pad) FROM t GROUP BY k",
    "SELECT * FROM t",
    "SELECT pad FROM t ORDER BY pad LIMIT 1",
    "SELECT COUNT(*) FROM t AS a JOIN t AS b ON a.ts = b.ts",
    "SELECT ts, ROW_NUMBER() OVER (ORDER BY pad) FROM t",
    "UPDATE t SET k = 0",
    // `k >= 0` alone would delete page by page and complete.
    "DELETE FROM t WHERE k + 0 >= 0",
    "CREATE INDEX t_pad ON t (pad)",
];

#[test]
fn peak_heap_stays_near_the_limit() {
    let dir = std::env::temp_dir().join(format!("squishdb_peak_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut failures = Vec::new();
    for (shape, rows, pad) in SHAPES {
        let csv = dir.join("in.csv");
        let mut f = std::io::BufWriter::new(std::fs::File::create(&csv).unwrap());
        writeln!(f, "ts,k,v,pad").unwrap();
        for i in 0..rows {
            // Every eighth byte changes per row, so neither pages nor dictionaries shrink to nothing.
            writeln!(f, "{},{},{}.5,x{:0pad$}", 1_700_000_000 + i, i % 7, i % 1000, i * 48271).unwrap();
        }
        f.into_inner().unwrap().sync_all().unwrap();
        let opts = DbOptions {
            parallel_workers: 1,
            memory_limit: Some(LIMIT),
            ..DbOptions::default()
        };
        let mut db = Database::open_with_options(dir.join(format!("{shape}.sqdb")), opts).unwrap();
        let mut check = |name: &str, limited: bool, bytes: usize| {
            let ratio = bytes as f64 / LIMIT as f64;
            let outcome = if limited { "MemoryLimit" } else { "complete" };
            println!("{shape:<7} {ratio:5.2}x the limit  {outcome:<11} {name}");
            if bytes > 2 * LIMIT {
                failures.push(format!("{shape} {name}: {ratio:.2}"));
            }
        };

        let options = CsvOptions { cluster_by: vec!["k".into()], ..CsvOptions::default() };
        let (res, bytes) = peak(|| import_csv(&mut db, &csv, "t", &options));
        assert_eq!(res.unwrap().rows, rows as u64);
        check("import", false, bytes);
        let (res, bytes) = peak(|| export_csv(&mut db, "t", std::io::sink(), &options));
        assert_eq!(res.unwrap(), rows as u64);
        check("export", false, bytes);
        let (res, bytes) = peak(|| db.vacuum());
        res.unwrap();
        check("VACUUM", false, bytes);

        for sql in QUERIES {
            let (res, bytes) = peak(|| db.execute(sql).map(drop));
            let limited = matches!(res, Err(Error::MemoryLimit(_)));
            assert!(limited || res.is_ok(), "{sql}: {res:?}");
            check(sql, limited, bytes);
            assert_eq!(db.count_rows("t").unwrap(), rows as u64, "{sql}");
        }

        db.begin().unwrap();
        let (res, bytes) = peak(|| {
            (0..).try_for_each(|i| {
                db.insert_row("t", vec![Value::Integer(i), Value::Null, Value::Null, Value::Text("p".repeat(pad))])
                    .map(drop)
            })
        });
        assert!(matches!(res, Err(Error::MemoryLimit(_))), "{res:?}");
        check("INSERT in one transaction", true, bytes);
        let (res, bytes) = peak(|| db.commit());
        res.unwrap();
        check("COMMIT", false, bytes);
        drop(db);
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(failures.is_empty(), "above twice the limit: {failures:#?}");
}
