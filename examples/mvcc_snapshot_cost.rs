//! Measures what an MVCC snapshot costs readers and writers.
//!
//! Run with `cargo run --release --example mvcc_snapshot_cost`.
//! `begin()` on a read-only connection creates a snapshot and runs no query, so its numbers
//! are the snapshot cost alone.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::Relaxed};
use std::sync::Barrier;
use std::time::{Duration, Instant};

use squishdb::{DbOptions, MvccConnection, SharedDatabase};

/// Bytes allocated and not yet freed by the whole process.
static LIVE: AtomicI64 = AtomicI64::new(0);
thread_local! {
    /// Bytes this thread ever allocated.
    static ALLOCATED: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size() as i64, Relaxed);
        let _ = ALLOCATED.try_with(|a| a.set(a.get() + layout.size() as u64));
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as i64, Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

const CHECKPOINT_ROWS: usize = 16_384;
const NARROW: usize = 1;
const WIDE: usize = 10;

/// Creates table `t` with `buffered` rows that are not in pages yet, plus `extra_tables` tables
/// with one page each.
fn setup(dir: &std::path::Path, buffered: usize, text_cols: usize, extra_tables: usize) -> SharedDatabase {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let opts = DbOptions {
        page_rows: 8192,
        auto_checkpoint_rows: CHECKPOINT_ROWS,
        sync_wal: false,
        ..DbOptions::default()
    };
    let shared = SharedDatabase::open_with_options(dir.join("bench.sqdb"), opts).unwrap();
    let mut conn = shared.connect();
    for t in 0..extra_tables {
        conn.execute(&format!(
            "CREATE TABLE extra_{t} (id INTEGER PRIMARY KEY, a TEXT, b REAL);
             INSERT INTO extra_{t} (a, b) VALUES ('x', 1.0), ('y', 2.0);"
        ))
        .unwrap();
    }
    if extra_tables > 0 {
        shared.checkpoint().unwrap();
    }
    let cols: Vec<String> = (0..text_cols).map(|c| format!("c{c} TEXT")).collect();
    conn.execute(&format!(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, {})",
        cols.join(", ")
    ))
    .unwrap();
    let ids: Vec<usize> = (1..=buffered).collect();
    for chunk in ids.chunks(1024) {
        let rows: Vec<String> = chunk
            .iter()
            .map(|id| {
                let text: Vec<String> =
                    (0..text_cols).map(|c| format!("'row {id:08} column {c:02} text'")).collect();
                format!("({id}, 0, {})", text.join(", "))
            })
            .collect();
        conn.execute(&format!("INSERT INTO t VALUES {}", rows.join(", "))).unwrap();
    }
    shared
}

/// Returns (p50, p95) in microseconds.
fn percentiles(mut v: Vec<Duration>) -> (f64, f64) {
    v.sort();
    let at = |q: usize| v[(v.len() - 1) * q / 100].as_secs_f64() * 1e6;
    (at(50), at(95))
}

fn time(f: impl FnOnce()) -> Duration {
    let start = Instant::now();
    f();
    start.elapsed()
}

fn snapshot(conn: &mut MvccConnection) {
    conn.begin().unwrap();
}

fn main() {
    let dir = std::env::temp_dir().join(format!("squishdb_snapshot_cost_{}", std::process::id()));
    let fills = [("empty", 0), ("half", CHECKPOINT_ROWS / 2), ("near", CHECKPOINT_ROWS - 200)];

    println!("## One snapshot, no other connections\n");
    println!("| Buffered rows | Text columns | Extra tables | Allocated bytes | p50 us | p95 us |");
    println!("|---|---:|---:|---:|---:|---:|");
    for text_cols in [NARROW, WIDE] {
        for extra in [0, 200] {
            for (name, rows) in fills {
                let shared = setup(&dir, rows, text_cols, extra);
                let mut conn = shared.connect_readonly();
                let mut times = Vec::new();
                let mut bytes = 0;
                for _ in 0..100 {
                    let before = ALLOCATED.get();
                    times.push(time(|| snapshot(&mut conn)));
                    bytes = ALLOCATED.get() - before;
                    conn.rollback().unwrap();
                }
                let (p50, p95) = percentiles(times);
                println!("| {name} ({rows}) | {text_cols} | {extra} | {bytes} | {p50:.0} | {p95:.0} |");
            }
        }
    }

    println!("\n## Readers with one concurrent writer, {WIDE} text columns\n");
    println!("Each reader runs a one-row autocommit SELECT and opens one snapshot every 20 ms. The writer \
              updates one row, then waits 1 ms.\n");
    println!("| Buffered rows | Readers | Read p50 us | Read p95 us | Snapshot p50 us | Snapshot p95 us | Writes | Write p50 us | Write p95 us |");
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|");
    for (name, rows) in fills {
        let shared = setup(&dir, rows.max(1), WIDE, 0);
        for readers in [0, 1, 8, 32] {
            let stop = AtomicBool::new(false);
            let start = Barrier::new(readers + 1);
            let (reads, snaps, writes) = std::thread::scope(|s| {
                let handles: Vec<_> = (0..readers)
                    .map(|_| {
                        s.spawn(|| {
                            let mut conn = shared.connect_readonly();
                            let (mut reads, mut snaps) = (Vec::new(), Vec::new());
                            start.wait();
                            while !stop.load(Relaxed) {
                                reads.push(time(|| {
                                    conn.execute("SELECT n FROM t WHERE id = 1").unwrap();
                                }));
                                snaps.push(time(|| snapshot(&mut conn)));
                                conn.rollback().unwrap();
                                std::thread::sleep(Duration::from_millis(20));
                            }
                            (reads, snaps)
                        })
                    })
                    .collect();
                let writer = s.spawn(|| {
                    let mut conn = shared.connect();
                    let mut writes = Vec::new();
                    start.wait();
                    while !stop.load(Relaxed) {
                        let id = writes.len() * 7919 % rows.max(1) + 1;
                        writes.push(time(|| {
                            conn.execute(&format!("UPDATE t SET n = n + 1 WHERE id = {id}")).unwrap();
                        }));
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    writes
                });
                // A timer ends the run. Constant readers can keep the writer waiting for the
                // commit file lock, so the writer cannot decide when to stop.
                std::thread::sleep(Duration::from_secs(2));
                stop.store(true, Relaxed);
                let writes = writer.join().unwrap();
                let (mut reads, mut snaps) = (Vec::new(), Vec::new());
                for h in handles {
                    let (r, s) = h.join().unwrap();
                    reads.extend(r);
                    snaps.extend(s);
                }
                (reads, snaps, writes)
            });
            let cell = |v: Vec<Duration>| {
                if v.is_empty() {
                    return "- | -".to_string();
                }
                let (p50, p95) = percentiles(v);
                format!("{p50:.0} | {p95:.0}")
            };
            println!("| {name} | {readers} | {} | {} | {} | {} |", cell(reads), cell(snaps), writes.len(), cell(writes));
        }
    }

    println!("\n## One-row INSERT without readers, {WIDE} text columns\n");
    println!("| Buffered rows | p50 us | p95 us |");
    println!("|---|---:|---:|");
    for (name, rows) in fills {
        let shared = setup(&dir, rows, WIDE, 0);
        let mut conn = shared.connect();
        let times = (0..150)
            .map(|i| {
                time(|| {
                    conn.execute(&format!("INSERT INTO t (n, c0) VALUES ({i}, 'new')")).unwrap();
                })
            })
            .collect();
        let (p50, p95) = percentiles(times);
        println!("| {name} | {p50:.0} | {p95:.0} |");
    }

    println!("\n## Memory held by open snapshots, near-checkpoint buffer, {WIDE} text columns\n");
    println!("The writer updates 10 rows after each snapshot, so every reader has its own version.\n");
    println!("| Readers | Held while open (bytes) | Held after the readers drop (bytes) |");
    println!("|---:|---:|---:|");
    for readers in [1, 8, 32] {
        let shared = setup(&dir, CHECKPOINT_ROWS - 200, WIDE, 0);
        let mut writer = shared.connect();
        writer.execute("UPDATE t SET n = n + 1 WHERE id = 1").unwrap();
        let before = LIVE.load(Relaxed);
        let mut open: Vec<MvccConnection> = Vec::new();
        for r in 0..readers {
            let mut conn = shared.connect_readonly();
            snapshot(&mut conn);
            open.push(conn);
            let low = r * 10 + 1;
            writer
                .execute(&format!("UPDATE t SET n = n + 1 WHERE id BETWEEN {low} AND {}", low + 9))
                .unwrap();
        }
        let held = LIVE.load(Relaxed) - before;
        drop(open);
        println!("| {readers} | {held} | {} |", LIVE.load(Relaxed) - before);
    }

    let _ = std::fs::remove_dir_all(&dir);
}
