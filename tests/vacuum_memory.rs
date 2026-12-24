//! Peak heap use of `VACUUM` on tables that are larger than its sort budget.
//!
//! This file has one test because the allocator counts the whole process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use squishdb::pax::CompressionProfile;
use squishdb::types::Value;
use squishdb::{Database, DbOptions};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const ROWS: i64 = 60_000;
const PAD: usize = 4000;
const LIMIT: usize = 128 << 20;

#[test]
fn vacuum_heap_stays_below_the_table_size() {
    let path = std::env::temp_dir().join(format!("squishdb-vacuum-memory-{}.sqdb", std::process::id()));
    for clustered in [false, true] {
        let _ = std::fs::remove_file(&path);
        let opts = DbOptions {
            page_rows: 512,
            compression: CompressionProfile::None,
            parallel_workers: 4,
            ..DbOptions::default()
        };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        let cluster = if clustered { " CLUSTER BY (k)" } else { "" };
        db.execute(&format!("CREATE TABLE t (k INTEGER, pad BLOB){cluster}; CREATE INDEX t_k ON t (k);"))
            .unwrap();
        for from in (0..ROWS).step_by(10_240) {
            let row = |i: i64| {
                let pad: Vec<u8> = i.to_le_bytes().into_iter().cycle().take(PAD).collect();
                vec![Value::Integer(i * 7919 % 100_003), Value::Blob(pad)]
            };
            db.bulk_insert("t", (from..ROWS.min(from + 10_240)).map(row).collect())
                .unwrap();
        }
        db.checkpoint().unwrap();

        let start = LIVE.load(Relaxed);
        PEAK.store(start, Relaxed);
        db.vacuum().unwrap();
        let peak = PEAK.load(Relaxed) - start;
        println!("clustered={clustered}: {} MiB of rows, {} MiB peak heap", ROWS as usize * PAD >> 20, peak >> 20);
        assert!(peak < LIMIT, "clustered={clustered}: VACUUM allocated {peak} bytes");
        assert_eq!(db.count_rows("t").unwrap(), ROWS as u64);
    }
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}.lock", path.display()));
}
