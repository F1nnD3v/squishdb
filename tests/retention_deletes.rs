//! Zone-map deletes against the full-row path. `AND 1 = 1` keeps the same rows but is not a
//! single comparison, so it forces the full-row path.

use std::path::{Path, PathBuf};

use squishdb::types::{Error, Value};
use squishdb::{Database, DbOptions, QueryResult, SharedDatabase};

const PAGE_ROWS: usize = 8;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let t = TempDb(std::env::temp_dir().join(format!(
            "squishdb_retention_{}_{}.sqdb",
            name,
            std::process::id()
        )));
        t.remove();
        t
    }

    fn sidecar(&self, suffix: &str) -> PathBuf {
        PathBuf::from(format!("{}{}", self.0.display(), suffix))
    }

    fn remove(&self) {
        for s in ["", "-wal", ".lock", ".vacuum", "-mvcc.log", "-mvcc.commit.lock", "-mvcc.snap.lock"] {
            let _ = std::fs::remove_file(self.sidecar(s));
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        self.remove();
    }
}

fn options() -> DbOptions {
    DbOptions {
        page_rows: PAGE_ROWS,
        ..DbOptions::default()
    }
}

fn open(path: &Path) -> Database {
    Database::open_with_options(path, options()).unwrap()
}

fn affected(res: Vec<QueryResult>) -> usize {
    match res.last() {
        Some(QueryResult::Affected(n)) => *n,
        other => panic!("expected an affected count, got {other:?}"),
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    match db.execute(sql).unwrap().pop() {
        Some(QueryResult::Rows { rows, .. }) => rows,
        other => panic!("expected rows, got {other:?}"),
    }
}

/// Rowids and values in scan order. `{:?}` keeps -0.0 and NaN distinct from other values.
fn dump(db: &mut Database) -> String {
    format!("{:?}", db.scan_all("r").unwrap())
}

/// Runs `setup` on two databases, deletes with `filter` on both paths, and compares counts and
/// rows before a checkpoint, after it, after a reopen, and after `VACUUM`.
fn compare(name: &str, setup: &dyn Fn(&mut Database), filter: &str) -> usize {
    let (a, b) = (
        TempDb::new(&format!("{name}_zone")),
        TempDb::new(&format!("{name}_full")),
    );
    let (mut fast, mut full) = (open(&a.0), open(&b.0));
    setup(&mut fast);
    setup(&mut full);
    assert_eq!(dump(&mut fast), dump(&mut full), "{name}: setup");

    let n = affected(fast.execute(&format!("DELETE FROM r WHERE {filter}")).unwrap());
    let m = affected(
        full.execute(&format!("DELETE FROM r WHERE {filter} AND 1 = 1"))
            .unwrap(),
    );
    assert_eq!(n, m, "{name}: affected rows for {filter}");
    assert_eq!(dump(&mut fast), dump(&mut full), "{name}: {filter}");
    for db in [&mut fast, &mut full] {
        db.checkpoint().unwrap();
    }
    assert_eq!(dump(&mut fast), dump(&mut full), "{name}: checkpoint, {filter}");
    drop((fast, full));
    let (mut fast, mut full) = (open(&a.0), open(&b.0));
    assert_eq!(dump(&mut fast), dump(&mut full), "{name}: reopen, {filter}");
    for db in [&mut fast, &mut full] {
        db.vacuum().unwrap();
    }
    assert_eq!(dump(&mut fast), dump(&mut full), "{name}: vacuum, {filter}");
    n
}

/// `n` checkpointed rows with `ts` equal to the row position.
fn load(db: &mut Database, n: i64) {
    db.execute("CREATE TABLE r (ts INTEGER, v TEXT)").unwrap();
    let batch = (0..n)
        .map(|i| vec![Value::Integer(i), Value::Text(format!("v{i}"))])
        .collect();
    db.bulk_insert("r", batch).unwrap();
    db.checkpoint().unwrap();
}

#[test]
fn cutoffs_around_page_boundaries() {
    // Pages hold 0..=7, 8..=15, 16..=23, 24..=31.
    for cutoff in [-1, 0, 1, 7, 8, 9, 15, 16, 30, 31, 32, 99] {
        let expect = [
            ("ts <", cutoff.clamp(0, 32)),
            ("ts <=", (cutoff + 1).clamp(0, 32)),
            ("ts >", (31 - cutoff).clamp(0, 32)),
            ("ts >=", (32 - cutoff).clamp(0, 32)),
        ];
        for (op, n) in expect {
            let got = compare("bounds", &|db| load(db, 32), &format!("{op} {cutoff}"));
            assert_eq!(got as i64, n, "{op} {cutoff}");
        }
    }
    for (filter, n) in [("8 > ts", 8), ("8 >= r.ts", 9), ("ts < 7.5", 8), ("ts < 4 + 4", 8)] {
        assert_eq!(compare("forms", &|db| load(db, 32), filter), n, "{filter}");
    }
}

#[test]
fn null_timestamps_survive() {
    let setup = |db: &mut Database| {
        load(db, 16);
        // One page where every non-NULL value is expired, one page of only NULLs, one hot NULL.
        let page = |f: &dyn Fn(i64) -> Value| (0..8).map(|i| vec![f(i), Value::Null]).collect();
        db.bulk_insert("r", page(&|i| if i == 3 { Value::Null } else { Value::Integer(i) }))
            .unwrap();
        db.checkpoint().unwrap();
        db.bulk_insert("r", page(&|_| Value::Null)).unwrap();
        db.checkpoint().unwrap();
        db.execute("INSERT INTO r VALUES (NULL, 'hot'), (1, 'hot')").unwrap();
    };
    assert_eq!(compare("nulls", &setup, "ts < 100"), 16 + 7 + 1);
    assert_eq!(compare("nulls", &setup, "ts < NULL"), 0);
}

#[test]
fn prior_deletions_hot_rows_and_added_columns() {
    let deleted = |db: &mut Database| {
        load(db, 40);
        db.execute("DELETE FROM r WHERE v = 'v3' OR v = 'v7' OR v = 'v18'").unwrap();
        // Every row of the second page is gone before the retention delete.
        db.execute("DELETE FROM r WHERE v >= 'v8' AND v <= 'v9' OR ts >= 10 AND ts < 16").unwrap();
        db.execute("UPDATE r SET ts = 1000 WHERE ts = 2").unwrap();
        db.execute("INSERT INTO r VALUES (5, 'hot'), (50, 'hot'), (6, 'hot')").unwrap();
    };
    for cutoff in [3, 8, 16, 18, 19, 24, 40, 2000] {
        compare("prior", &deleted, &format!("ts < {cutoff}"));
    }
    // Old pages have no zone map for `added` and read its default.
    let added = |db: &mut Database| {
        load(db, 16);
        db.execute("ALTER TABLE r ADD COLUMN added INTEGER DEFAULT 5").unwrap();
        db.execute("INSERT INTO r VALUES (1, 'new', 9), (2, 'new', NULL)").unwrap();
    };
    assert_eq!(compare("added", &added, "added < 5"), 0);
    assert_eq!(compare("added", &added, "added <= 5"), 16);
}

/// Random types, NULLs, order, page fill, prior deletes, and unflushed rows.
#[test]
fn random_tables_match_the_full_row_path() {
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut next = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    for case in 0..120 {
        let kind = ["INTEGER", "REAL", "TEXT", "INTEGER PRIMARY KEY"][next(4) as usize];
        let n = 1 + next(60) as i64;
        let sorted = next(2) == 0;
        let null_every = if kind.ends_with("KEY") { u64::MAX } else { 2 + next(40) };
        let mut keys: Vec<i64> = (0..n).collect();
        if !sorted {
            for i in (1..keys.len()).rev() {
                keys.swap(i, next(i as u64 + 1) as usize);
            }
        }
        let mut batch: Vec<Vec<Value>> = Vec::new();
        for (i, &k) in keys.iter().enumerate() {
            let ts = if next(null_every) == 0 {
                Value::Null
            } else {
                match kind {
                    "REAL" if next(25) == 0 => Value::Real(f64::NAN),
                    "REAL" => Value::Real(k as f64 / 2.0),
                    // Some values are longer than the 64 bytes a zone map can hold.
                    "TEXT" if next(25) == 0 => Value::Text(format!("{k:03}{}", "x".repeat(70))),
                    "TEXT" => Value::Text(format!("{k:03}")),
                    _ => Value::Integer(k),
                }
            };
            batch.push(vec![ts, Value::Integer(i as i64)]);
        }
        let hot = next(n as u64 + 1) as usize;
        let kill = next(n as u64) as i64;
        let setup = |db: &mut Database| {
            db.execute(&format!("CREATE TABLE r (ts {kind}, id INTEGER)")).unwrap();
            let (paged, buffered) = batch.split_at(n as usize - hot);
            db.bulk_insert("r", paged.to_vec()).unwrap();
            db.checkpoint().unwrap();
            db.insert_batch("r", buffered.to_vec()).unwrap();
            db.execute(&format!("DELETE FROM r WHERE id = {kill} OR id = {}", kill / 2)).unwrap();
        };
        let cut = next(n as u64 + 2) as i64 - 1;
        let lit = match kind {
            "REAL" => format!("{}", cut as f64 / 2.0),
            "TEXT" => format!("'{:03}'", cut.max(0)),
            _ => cut.to_string(),
        };
        let op = ["<", "<=", ">", ">="][next(4) as usize];
        compare(&format!("random{case}"), &setup, &format!("ts {op} {lit}"));
    }
}

#[test]
fn now_is_resolved_once() {
    let t = TempDb::new("now");
    let mut db = open(&t.0);
    load(&mut db, 32);
    db.execute("INSERT INTO r SELECT NOW('s') + 1000, v FROM r WHERE ts < 5").unwrap();
    assert_eq!(affected(db.execute("DELETE FROM r WHERE ts < NOW('s') - 60").unwrap()), 32);
    assert_eq!(db.count_rows("r").unwrap(), 5);
}

#[test]
fn rollback_restores_rows() {
    let t = TempDb::new("rollback");
    let mut db = open(&t.0);
    load(&mut db, 32);
    db.execute("INSERT INTO r VALUES (1, 'hot')").unwrap();
    let before = dump(&mut db);
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM r WHERE ts < 4").unwrap();
    let inside = dump(&mut db);
    db.execute("SAVEPOINT s").unwrap();
    assert_eq!(affected(db.execute("DELETE FROM r WHERE ts < 20").unwrap()), 16);
    db.execute("ROLLBACK TO s").unwrap();
    assert_eq!(dump(&mut db), inside);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(dump(&mut db), before);
    drop(db);
    assert_eq!(dump(&mut open(&t.0)), before);
}

#[test]
fn indexes_and_unique_keys_after_a_retention_delete() {
    let t = TempDb::new("index");
    let mut db = open(&t.0);
    load(&mut db, 32);
    db.execute("CREATE INDEX r_ts ON r USING BTREE (ts)").unwrap();
    db.execute("CREATE UNIQUE INDEX r_v ON r (v)").unwrap();
    db.checkpoint().unwrap();
    assert_eq!(affected(db.execute("DELETE FROM r WHERE ts < 20").unwrap()), 20);
    for _ in 0..2 {
        assert!(rows(&mut db, "SELECT ts FROM r WHERE v = 'v5'").is_empty());
        assert_eq!(rows(&mut db, "SELECT ts FROM r WHERE v = 'v20'").len(), 1);
        assert_eq!(rows(&mut db, "SELECT ts FROM r WHERE ts >= 10 AND ts <= 21").len(), 2);
        db.checkpoint().unwrap();
    }
    db.execute("INSERT INTO r VALUES (5, 'v5')").unwrap();
    assert!(db.execute("INSERT INTO r VALUES (25, 'v25')").is_err());
}

#[test]
fn foreign_keys_still_cascade_and_restrict() {
    for (action, ok) in [("CASCADE", true), ("RESTRICT", false)] {
        let t = TempDb::new(&format!("fk_{action}"));
        let mut db = open(&t.0);
        db.execute(&format!(
            "CREATE TABLE p (ts INTEGER PRIMARY KEY);
             CREATE TABLE c (pid INTEGER REFERENCES p(ts) ON DELETE {action})"
        ))
        .unwrap();
        db.bulk_insert("p", (0..32).map(|i| vec![Value::Integer(i)]).collect()).unwrap();
        db.bulk_insert("c", (0..32).map(|i| vec![Value::Integer(i)]).collect()).unwrap();
        db.checkpoint().unwrap();
        let res = db.execute("DELETE FROM p WHERE ts < 16");
        assert_eq!(res.is_ok(), ok, "{action}");
        let left = if ok { 16 } else { 32 };
        assert_eq!(db.count_rows("p").unwrap(), left, "{action}");
        assert_eq!(db.count_rows("c").unwrap(), left, "{action}");
        // Deleting from the child table itself needs no cascade.
        let n = affected(db.execute("DELETE FROM c WHERE pid < 24").unwrap());
        assert_eq!(n as u64, left - 8, "{action}");
    }
}

#[test]
fn old_readers_and_conflicts_on_a_shared_database() {
    let t = TempDb::new("mvcc");
    load(&mut open(&t.0), 32);
    let shared = SharedDatabase::open_with_options(&t.0, options()).unwrap();
    let count = |conn: &mut squishdb::MvccConnection| match conn
        .execute("SELECT COUNT(*) FROM r")
        .unwrap()
        .pop()
    {
        Some(QueryResult::Rows { rows, .. }) => format!("{}", rows[0][0]),
        other => panic!("{other:?}"),
    };
    let (mut reader, mut sweeper, mut writer) =
        (shared.connect(), shared.connect(), shared.connect());
    reader.begin().unwrap();
    assert_eq!(count(&mut reader), "32");
    sweeper.begin().unwrap();
    assert_eq!(affected(sweeper.execute("DELETE FROM r WHERE ts < 16").unwrap()), 16);
    // `ts = 3` sits on a page that the sweep deletes without reading its values.
    writer.execute("UPDATE r SET v = 'new' WHERE ts = 3").unwrap();
    assert!(matches!(sweeper.commit(), Err(Error::Busy(_))));
    assert_eq!(count(&mut writer), "32");

    assert_eq!(affected(sweeper.execute("DELETE FROM r WHERE ts < 16").unwrap()), 16);
    assert_eq!(count(&mut reader), "32");
    reader.commit().unwrap();
    assert_eq!(count(&mut reader), "16");
}

/// Copies the files of an open database, with the WAL cut at every length inside the delete
/// frame. A torn frame keeps every row and a complete one replays the whole delete.
#[test]
fn recovery_replays_all_of_the_delete_or_none_of_it() {
    let (t, crash) = (TempDb::new("crash_src"), TempDb::new("crash_copy"));
    let mut db = open(&t.0);
    load(&mut db, 32);
    db.execute("INSERT INTO r VALUES (2, 'hot'), (90, 'hot')").unwrap();
    let before = dump(&mut db);
    let start = std::fs::metadata(t.sidecar("-wal")).unwrap().len() as usize;
    assert_eq!(affected(db.execute("DELETE FROM r WHERE ts < 20").unwrap()), 21);
    let after = dump(&mut db);
    let wal = std::fs::read(t.sidecar("-wal")).unwrap();
    assert!(wal.len() > start);
    let main = std::fs::read(&t.0).unwrap();
    for len in start..=wal.len() {
        crash.remove();
        std::fs::write(&crash.0, &main).unwrap();
        std::fs::write(crash.sidecar("-wal"), &wal[..len]).unwrap();
        let expect = if len == wal.len() { &after } else { &before };
        assert_eq!(&dump(&mut open(&crash.0)), expect, "WAL cut at {len}");
    }
}
