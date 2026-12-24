//! MVCC snapshots share rows and schema with the committed state. These tests check that sharing
//! never leaks a change between connections, and that a snapshot does not copy buffered rows.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use squishdb::types::{Error, Value};
use squishdb::{DbOptions, MvccConnection, QueryResult, SharedDatabase};

thread_local! {
    static ALLOCATED: Cell<i64> = const { Cell::new(0) };
    static LIVE: Cell<i64> = const { Cell::new(0) };
}

/// Counts bytes per thread, so tests that run at the same time do not affect each other.
struct Counting;

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size() as i64;
        let _ = ALLOCATED.try_with(|a| a.set(a.get() + size));
        let _ = LIVE.try_with(|l| l.set(l.get() + size));
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _ = LIVE.try_with(|l| l.set(l.get() - layout.size() as i64));
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

struct TestDb {
    dir: PathBuf,
    shared: SharedDatabase,
}

impl TestDb {
    fn new(name: &str, page_rows: usize, auto_checkpoint_rows: usize) -> Self {
        let dir = std::env::temp_dir().join(format!("squishdb_sharing_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let options = DbOptions {
            page_rows,
            auto_checkpoint_rows,
            ..DbOptions::default()
        };
        let shared = SharedDatabase::open_with_options(dir.join("t.sqdb"), options).unwrap();
        TestDb { dir, shared }
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Column names and rows as text, so results with different schemas compare.
fn query(conn: &mut MvccConnection, sql: &str) -> Vec<String> {
    match conn.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { columns, rows } => std::iter::once(columns.join(","))
            .chain(rows.iter().map(|r| format!("{r:?}")))
            .collect(),
        other => panic!("{other:?}"),
    }
}

fn insert_rows(conn: &mut MvccConnection, ids: std::ops::Range<i64>) {
    let rows: Vec<String> = ids.map(|i| format!("({i}, {i}, 'name {i:060}')")).collect();
    conn.execute(&format!("INSERT INTO t VALUES {}", rows.join(", "))).unwrap();
}

const CREATE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER, name TEXT)";
const ALL: &str = "SELECT * FROM t ORDER BY id";

#[test]
fn open_readers_keep_their_rows_and_schema_while_a_writer_commits() {
    let db = TestDb::new("versions", 100, 1_000_000);
    let mut writer = db.shared.connect();
    writer.execute(CREATE).unwrap();
    // Rows 0..300 are in pages with an index, and rows 300..500 are in the buffer.
    writer.execute("CREATE INDEX by_n ON t (n)").unwrap();
    insert_rows(&mut writer, 0..300);
    db.shared.checkpoint().unwrap();
    insert_rows(&mut writer, 300..500);

    let steps = [
        "INSERT INTO t VALUES (500, 1, 'new')",
        "UPDATE t SET n = -1 WHERE id = 310 OR id = 10",
        "DELETE FROM t WHERE id BETWEEN 350 AND 480",
        "DELETE FROM t WHERE id BETWEEN 0 AND 120",
        "ALTER TABLE t ADD COLUMN extra INTEGER DEFAULT 7",
        "UPDATE t SET extra = id WHERE id > 200",
        "CHECKPOINT",
        "DROP INDEX by_n",
        "ALTER TABLE t RENAME COLUMN name TO title",
        "INSERT INTO t VALUES (501, 2, 'after checkpoint', 3)",
        "ALTER TABLE t DROP COLUMN title",
        "CREATE INDEX by_extra ON t (extra)",
        "DROP TABLE t",
        "CREATE TABLE t (other TEXT)",
        "INSERT INTO t VALUES ('replaced')",
    ];
    let lookup = "SELECT * FROM t WHERE n = 310";
    let mut open = Vec::new();
    for step in steps {
        // No table `t` exists right before this step.
        let modes: &[bool] = if step.starts_with("CREATE TABLE") { &[] } else { &[true, false] };
        for &read_only in modes {
            let mut reader = if read_only { db.shared.connect_readonly() } else { db.shared.connect() };
            reader.begin().unwrap();
            let sql = if step.contains("'replaced'") { "SELECT * FROM t" } else { ALL };
            let rows = query(&mut reader, sql);
            let looked_up = (sql == ALL).then(|| query(&mut reader, lookup));
            open.push((step, reader, sql, rows, looked_up));
        }
        writer.execute(step).unwrap();
        for (opened_before, reader, sql, rows, looked_up) in &mut open {
            assert_eq!(&query(reader, sql), rows, "opened before {opened_before}, after {step}");
            if let Some(expected) = looked_up {
                assert_eq!(&query(reader, lookup), expected, "opened before {opened_before}, after {step}");
            }
        }
    }
    assert_eq!(query(&mut writer, "SELECT * FROM t"), ["other", "[Text(\"replaced\")]"]);
}

#[test]
fn savepoints_and_rollbacks_stay_inside_their_connection() {
    let db = TestDb::new("savepoints", 100, 1_000_000);
    let mut conn = db.shared.connect();
    conn.execute(CREATE).unwrap();
    insert_rows(&mut conn, 0..200);
    db.shared.checkpoint().unwrap();
    insert_rows(&mut conn, 200..400);
    let committed = query(&mut conn, ALL);
    let mut other = db.shared.connect_readonly();

    conn.begin().unwrap();
    conn.execute("DELETE FROM t WHERE id < 250").unwrap();
    let level_1 = query(&mut conn, ALL);
    conn.execute("SAVEPOINT a; UPDATE t SET n = 0; ALTER TABLE t ADD COLUMN x INTEGER DEFAULT 1").unwrap();
    let level_2 = query(&mut conn, ALL);
    conn.execute("SAVEPOINT b; DELETE FROM t WHERE id > 300").unwrap();
    assert_eq!(query(&mut other, ALL), committed);

    conn.execute("ROLLBACK TO SAVEPOINT b").unwrap();
    assert_eq!(query(&mut conn, ALL), level_2);
    conn.execute("ROLLBACK TO SAVEPOINT a").unwrap();
    assert_eq!(query(&mut conn, ALL), level_1);
    // The savepoint stays usable after a rollback to it.
    conn.execute("INSERT INTO t VALUES (900, 9, 'x'); ROLLBACK TO SAVEPOINT a").unwrap();
    assert_eq!(query(&mut conn, ALL), level_1);
    assert_eq!(query(&mut other, ALL), committed);
    conn.rollback().unwrap();
    assert_eq!(query(&mut conn, ALL), committed);
}

#[test]
fn a_rejected_commit_changes_neither_committed_state_nor_open_snapshots() {
    let db = TestDb::new("rejected", 100, 1_000_000);
    let mut a = db.shared.connect();
    a.execute(CREATE).unwrap();
    a.execute("CREATE UNIQUE INDEX one_name ON t (name)").unwrap();
    insert_rows(&mut a, 0..300);

    // The commit applies the DELETE before it finds the duplicate name.
    a.execute("BEGIN; DELETE FROM t WHERE id < 100; INSERT INTO t VALUES (1000, 1, 'taken')").unwrap();
    let mut b = db.shared.connect();
    b.execute("INSERT INTO t VALUES (2000, 1, 'taken')").unwrap();
    let mut reader = db.shared.connect_readonly();
    reader.begin().unwrap();
    let before = query(&mut reader, ALL);
    assert_eq!(before.len(), 302);

    assert!(a.commit().is_err());
    assert_eq!(query(&mut reader, ALL), before);
    assert_eq!(query(&mut b, ALL), before);

    a.execute("BEGIN; UPDATE t SET n = 1 WHERE id = 5").unwrap();
    b.execute("UPDATE t SET n = 2 WHERE id = 5").unwrap();
    assert!(matches!(a.commit(), Err(Error::Busy(_))));
    assert_eq!(query(&mut reader, ALL), before);
}

#[test]
fn concurrent_readers_see_whole_commits_across_checkpoints() {
    let db = TestDb::new("threads", 64, 700);
    let mut setup = db.shared.connect();
    setup.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER)").unwrap();
    let rows: Vec<String> = (0..300).map(|i| format!("({i}, 100)")).collect();
    setup.execute(&format!("INSERT INTO t VALUES {}", rows.join(", "))).unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                let mut conn = db.shared.connect_readonly();
                while !done.load(Relaxed) {
                    conn.begin().unwrap();
                    let first = query(&mut conn, "SELECT id, n FROM t ORDER BY id");
                    let total = query(&mut conn, "SELECT SUM(n) FROM t WHERE id < 300");
                    assert!(total[1].contains("30000"), "{total:?}");
                    assert_eq!(query(&mut conn, "SELECT id, n FROM t ORDER BY id"), first);
                    conn.rollback().unwrap();
                    // Constant shared locks would keep the writer waiting for the commit lock.
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
            });
        }
        let mut writer = db.shared.connect();
        for i in 0..200i64 {
            let (from, to) = (i * 7 % 300, (i * 7 + 150) % 300);
            let new_rows: Vec<String> = (0..5).map(|k| format!("({}, 1)", 1000 + i * 5 + k)).collect();
            writer
                .execute(&format!(
                    "BEGIN; UPDATE t SET n = n - 3 WHERE id = {from}; \
                     UPDATE t SET n = n + 3 WHERE id = {to}; INSERT INTO t VALUES {}; COMMIT",
                    new_rows.join(", ")
                ))
                .unwrap();
        }
        done.store(true, Relaxed);
    });
    let stats = db.shared.stats().unwrap();
    assert!(stats.tables[0].page_count > 0, "the writer crossed a checkpoint");
}

#[test]
fn snapshot_allocations_do_not_grow_with_buffered_rows_or_tables() {
    let db = TestDb::new("bytes", 8192, 1_000_000);
    let mut conn = db.shared.connect();
    conn.execute(CREATE).unwrap();
    let mut reader = db.shared.connect_readonly();
    let mut snapshot_bytes = || {
        let before = ALLOCATED.get();
        reader.begin().unwrap();
        let bytes = ALLOCATED.get() - before;
        reader.rollback().unwrap();
        bytes
    };
    let empty = snapshot_bytes();
    let live = LIVE.get();
    insert_rows(&mut conn, 0..10_000);
    let buffered = LIVE.get() - live;
    for i in 0..50 {
        conn.execute(&format!("CREATE TABLE other_{i} (a TEXT); INSERT INTO other_{i} VALUES ('x')")).unwrap();
    }
    assert!(buffered > 1_000_000, "{buffered}");
    assert_eq!(snapshot_bytes(), empty);

    // A one-row commit also copies a small part of the buffer.
    let before = ALLOCATED.get();
    conn.execute_params("INSERT INTO t VALUES (?, 1, 'x')", &[Value::Integer(20_000)]).unwrap();
    let write = ALLOCATED.get() - before;
    assert!(write < buffered / 10, "a one-row INSERT allocated {write} of {buffered} bytes");
}

#[test]
fn dropping_a_reader_releases_the_rows_only_it_kept() {
    let db = TestDb::new("retained", 8192, 1_000_000);
    let mut conn = db.shared.connect();
    conn.execute(CREATE).unwrap();
    insert_rows(&mut conn, 0..5_000);
    let mut reader = db.shared.connect_readonly();
    reader.begin().unwrap();
    let with_rows = LIVE.get();
    conn.execute("DELETE FROM t").unwrap();
    let kept = LIVE.get();
    assert_eq!(query(&mut reader, "SELECT COUNT(*) FROM t")[1], "[Integer(5000)]");
    drop(reader);
    let released = kept - LIVE.get();
    assert!(released > 5_000 * 60, "released {released} of {with_rows} live bytes");
}
