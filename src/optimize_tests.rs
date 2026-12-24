//! Failures and interruptions while a plan is applied.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use super::*;
use crate::fault::{self, Phase, Point};
use crate::types::Value;
use crate::{CheckOutcome, QueryResult};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("squishdb-opt-test-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }

    fn db(&self) -> PathBuf {
        self.0.join("t.sqdb")
    }

    fn assert_no_temporary_files(&self, context: &str) {
        for entry in std::fs::read_dir(&self.0).unwrap() {
            let name = entry.unwrap().file_name().into_string().unwrap();
            assert!(!name.contains(".vacuum"), "{context}: left {name} behind");
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a process that dies now leaves behind.
fn copy_of(dir: &Path) -> TestDir {
    let to = TestDir::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name();
        if !name.to_str().unwrap().contains(".lock") {
            std::fs::copy(dir.join(&name), to.0.join(&name)).unwrap();
        }
    }
    to
}

fn open(path: &Path) -> Database {
    let options = DbOptions {
        page_rows: 32,
        auto_checkpoint_rows: usize::MAX,
        parallel_workers: 1,
        ..DbOptions::default()
    };
    Database::open_with_options(path, options).unwrap()
}

/// `readings` gets a new layout. `other` has its own key, a deleted row and pages encoded with
/// another profile. Both have rows that are only in the WAL.
fn build() -> TestDir {
    let dir = TestDir::new();
    let mut db = open(&dir.db());
    db.execute(
        "CREATE TABLE devices (id INTEGER PRIMARY KEY, name TEXT UNIQUE);
         CREATE TABLE readings (id INTEGER PRIMARY KEY, device INTEGER NOT NULL REFERENCES devices(id),
             label TEXT, temp REAL CHECK (temp > -100));
         CREATE TABLE other (k INTEGER, v TEXT) CLUSTER BY (v);
         CREATE INDEX r_label ON readings USING HASH (label);
         CREATE UNIQUE INDEX r_device ON readings (device, id DESC);
         CREATE INDEX o_k ON other (k);",
    )
    .unwrap();
    let devices = (0..7).map(|d| vec![Value::Integer(d), Value::Text(format!("device {d}"))]);
    db.insert_batch("devices", devices.collect()).unwrap();
    let reading = |i: i64| {
        let d = i * 5 % 7;
        let label = if i % 9 == 0 { Value::Null } else { Value::Text(format!("label {d}")) };
        vec![Value::Integer(i), Value::Integer(d), label, Value::Real(d as f64 + (i % 3) as f64 / 8.0)]
    };
    let other = |i: i64| vec![Value::Integer(i), Value::Text(format!("v{}", i * 31 % 17))];
    db.insert_batch("readings", (0..300).map(reading).collect()).unwrap();
    db.insert_batch("other", (0..120).map(other).collect()).unwrap();
    db.options.compression = CompressionProfile::Fast;
    db.checkpoint().unwrap();
    db.options.compression = CompressionProfile::Balanced;
    db.execute("DELETE FROM other WHERE k = 40; DELETE FROM readings WHERE id = 13;").unwrap();
    db.insert_batch("readings", (300..340).map(reading).collect()).unwrap();
    db.insert_batch("other", (120..130).map(other).collect()).unwrap();
    // Dropping the handle would run a checkpoint.
    db.dirty = false;
    drop(db);
    assert!(std::fs::metadata(dir.0.join("t.sqdb-wal")).unwrap().len() > 0);
    dir
}

/// Every row with its rowid, every definition, and queries that use the indexes.
fn contents(db: &mut Database) -> Vec<String> {
    let mut out = Vec::new();
    for table in ["devices", "readings", "other"] {
        let mut rows = db.scan_all(table).unwrap();
        rows.sort_by_key(|r| r.rowid);
        out.extend(rows.iter().map(|r| format!("{table} {r:?}")));
        let mut schema = db.table_schema(table).unwrap().clone();
        schema.cluster_by.clear();
        out.push(format!("{schema:?}"));
    }
    for ix in &db.catalog.indexes {
        out.push(format!("{} {} {:?} {:?} {:?} {}", ix.name, ix.table_name, ix.columns, ix.desc, ix.kind, ix.unique));
    }
    for query in [
        "SELECT id FROM readings WHERE label = 'label 3' ORDER BY id",
        "SELECT id FROM readings WHERE device = 2 AND id > 100 ORDER BY id",
        "SELECT v FROM other WHERE k = 125",
        "SELECT d.name, COUNT(*) FROM readings r JOIN devices d ON d.id = r.device GROUP BY d.name ORDER BY d.name",
    ] {
        let QueryResult::Rows { rows, .. } = db.execute(query).unwrap().remove(0) else { panic!() };
        assert!(!rows.is_empty(), "{query}");
        out.push(format!("{query}: {rows:?}"));
    }
    out
}

fn plan(db: &mut Database) -> OptimizePlan {
    let options = OptimizeOptions {
        target: Target::Size,
        table: Some("readings".into()),
        queries: Vec::new(),
        sample_pages: 0,
        seed: 0,
    };
    let mut plan = db.plan_optimize(&options).unwrap();
    plan.tables[0].proposed =
        Some(Layout { key: vec!["device".into(), "temp".into()], profile: CompressionProfile::Max });
    plan
}

/// The stored bytes of a table's pages in page order, with ids and deleted slots.
fn stored_pages(db: &mut Database, table: &str) -> Vec<(u64, Vec<u32>, Vec<u8>)> {
    let t = db.find_table_idx(table).unwrap();
    let pages = db.catalog.tables[t].pages.clone();
    let mut out = Vec::new();
    for p in &pages {
        let bytes = db.storage.read_raw(p.offset, p.stored_len as usize).unwrap();
        out.push((p.page_id, p.deleted_slots.clone(), bytes));
    }
    out
}

fn is_new(db: &Database) -> bool {
    db.table_schema("readings").unwrap().cluster_by == ["device", "temp"]
}

fn assert_verified(path: &Path, context: &str) {
    let check = crate::check_database(path, true).unwrap();
    assert_eq!(check.outcome(), CheckOutcome::Verified, "{context}: {check}");
}

#[test]
fn only_the_planned_table_changes() {
    let dir = build();
    let mut db = open(&dir.db());
    let before = contents(&mut db);
    let plan = plan(&mut db);
    let first = stored_pages(&mut db, "other")[0].clone();

    let report = db.apply_optimize(&plan).unwrap();
    assert!(report.rewritten);
    assert_eq!(report.tables[0].bytes_after, db.table_bytes(db.find_table_idx("readings").unwrap()));
    assert_eq!(report.file_bytes_after, std::fs::metadata(dir.db()).unwrap().len());
    assert_eq!(db.table_schema("other").unwrap().cluster_by, ["v"]);
    // The full pages keep their bytes, their ids and the deleted slot.
    let copied = stored_pages(&mut db, "other");
    assert_eq!(copied[0], first);
    assert!(copied.iter().any(|p| !p.1.is_empty()));
    let mut ids: Vec<u64> = db.catalog.tables.iter().flat_map(|t| &t.pages).map(|p| p.page_id).collect();
    let pages = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), pages, "two pages share an id");

    drop(db);
    assert_verified(&dir.db(), "applied");
    let mut db = open(&dir.db());
    assert!(is_new(&db));
    assert_eq!(contents(&mut db), before);
    let file = std::fs::read(dir.db()).unwrap();
    assert!(!db.apply_optimize(&plan).unwrap().rewritten);
    assert!(std::fs::read(dir.db()).unwrap() == file);
    for bad in [
        "INSERT INTO readings VALUES (5, 1, 'x', 1.0)",
        "INSERT INTO readings VALUES (1000, 99, 'x', 1.0)",
        "INSERT INTO readings VALUES (1000, 1, 'x', -200.0)",
        "INSERT INTO readings VALUES (1000, NULL, 'x', 1.0)",
        "INSERT INTO devices VALUES (50, 'device 3')",
    ] {
        assert!(db.execute(bad).is_err(), "{bad}");
    }
    db.execute("INSERT INTO readings VALUES (1000, 1, 'x', 1.0); DELETE FROM other WHERE k = 3; CHECKPOINT;").unwrap();
    drop(db);
    assert_verified(&dir.db(), "used after the rewrite");
}

/// Fails every storage boundary once, or from there on, and looks at what is left.
#[test]
fn a_failure_at_any_boundary_keeps_the_rows() {
    let template = build();
    let mut db = open(&template.db());
    let (plan, before) = (plan(&mut db), contents(&mut db));
    db.dirty = false;
    drop(db);
    let run = |fail: Option<(usize, bool)>| {
        let dir = copy_of(&template.0);
        let mut db = open(&dir.db());
        let seen = Rc::new(RefCell::new(Vec::new()));
        let log = seen.clone();
        let handler: fault::Handler = Rc::new(move |point, phase| {
            log.borrow_mut().push((point, phase));
            let n = log.borrow().len() - 1;
            match fail {
                Some((at, sticky)) if n == at || (sticky && n > at) => Err(std::io::Error::other("injected")),
                _ => Ok(()),
            }
        });
        let result = fault::with(handler, || db.apply_optimize(&plan));
        let seen = seen.take();
        let context = format!("{fail:?} {:?}", fail.map(|(at, _)| seen[at]));
        dir.assert_no_temporary_files(&context);
        if !db.needs_reopen() {
            assert_eq!(contents(&mut db), before, "{context}, same handle");
            assert!(!is_new(&db) || result.is_ok(), "{context}: {result:?}");
        }
        db.dirty = false;
        drop(db);
        let mut db = open(&dir.db());
        assert_eq!(contents(&mut db), before, "{context}, reopened");
        assert!(is_new(&db) || result.is_err(), "{context}: reported a rewrite that is not there");
        db.dirty = false;
        drop(db);
        assert_verified(&dir.db(), &context);
        (seen, result.is_ok())
    };
    let (boundaries, ok) = run(None);
    assert!(ok);
    for point in [Point::PageWrite, Point::CatalogSync, Point::HeaderSync, Point::VacuumReplace, Point::VacuumReopen] {
        assert!(boundaries.iter().any(|b| b.0 == point), "{point:?} never ran");
    }
    let mut failed = 0;
    for (at, (point, _)) in boundaries.iter().enumerate() {
        // Page writes are alike, so every fifteenth of them is enough.
        if *point == Point::PageWrite && at % 15 != 0 {
            continue;
        }
        for sticky in [false, true] {
            failed += usize::from(!run(Some((at, sticky))).1);
        }
    }
    assert!(failed > 20, "only {failed} runs failed");
}

/// Copies the files at every boundary. Each copy is what a killed process leaves behind.
#[test]
fn an_interruption_at_any_boundary_keeps_the_rows() {
    let dir = build();
    let mut db = open(&dir.db());
    let (first, before) = (plan(&mut db), contents(&mut db));
    let copies = Rc::new(RefCell::new(Vec::new()));
    let (seen, from, count) = (copies.clone(), dir.0.clone(), Cell::new(0));
    let handler: fault::Handler = Rc::new(move |point, phase| {
        count.set(count.get() + 1);
        if point != Point::PageWrite || count.get() % 15 == 0 {
            seen.borrow_mut().push((point, phase, copy_of(&from)));
        }
        Ok(())
    });
    fault::with(handler, || db.apply_optimize(&first)).unwrap();
    let (mut old, mut new) = (0, 0);
    for (point, phase, copy) in copies.take() {
        let context = format!("{point:?} {phase:?}");
        let mut db = open(&copy.db());
        assert_eq!(contents(&mut db), before, "{context}");
        if is_new(&db) {
            new += 1;
            continue;
        }
        old += 1;
        assert_eq!(new, 0, "{context}: the old layout came back");
        // The leftovers do not stop a new plan.
        if phase == Phase::Before {
            let again = plan(&mut db);
            assert!(db.apply_optimize(&again).unwrap().rewritten, "{context}");
            assert_eq!(contents(&mut db), before, "{context}, second try");
            copy.assert_no_temporary_files(&context);
        }
    }
    assert!(old > 5 && new > 0, "{old} copies before and {new} after the replacement");
}

#[test]
fn a_damaged_copy_never_replaces_the_original() {
    let dir = build();
    let mut db = open(&dir.db());
    let (plan, before) = (plan(&mut db), contents(&mut db));
    let copy = dir.0.join("t.sqdb.vacuum");
    let handler: fault::Handler = Rc::new(move |point, phase| {
        // The last write to the copy is finished, and the comparison comes next.
        if (point, phase) == (Point::HeaderSync, Phase::After) {
            let mut bytes = std::fs::read(&copy)?;
            bytes[DATA_START_OFFSET as usize + 40] ^= 1;
            std::fs::write(&copy, bytes)?;
        }
        Ok(())
    });
    let error = fault::with(handler, || db.apply_optimize(&plan)).unwrap_err();
    assert!(matches!(&error, Error::Corruption(m) if m.contains("rewritten copy")), "{error}");
    dir.assert_no_temporary_files("damaged copy");
    assert_eq!(contents(&mut db), before);
    assert!(!is_new(&db));
}

/// The limit of a handle also holds for the rewrite, wherever it stops.
#[test]
fn a_memory_limit_that_stops_the_rewrite_keeps_the_original() {
    let dir = build();
    let mut db = open(&dir.db());
    let before = contents(&mut db);
    db.checkpoint().unwrap();
    let plan = plan(&mut db);
    let file = std::fs::read(dir.db()).unwrap();
    let mut stopped = 0;
    for shift in 8..24 {
        db.set_memory_limit(Some(1 << shift));
        let result = db.apply_optimize(&plan);
        dir.assert_no_temporary_files(&format!("limit 2^{shift}"));
        if result.is_err() {
            assert!(matches!(result, Err(Error::MemoryLimit(_))), "2^{shift}: {result:?}");
            assert!(std::fs::read(dir.db()).unwrap() == file, "2^{shift}: the file changed");
            assert!(!is_new(&db));
            stopped += 1;
            continue;
        }
        assert!(stopped > 0 && result.unwrap().rewritten);
        assert!(is_new(&db));
        let pages = db.catalog.tables[db.find_table_idx("readings").unwrap()].pages.clone();
        assert!(pages[0].row_count < 32, "the limit ends pages early");
        // Pages that ended at the byte limit count as full, so there is nothing left to do.
        assert!(!db.apply_optimize(&plan).unwrap().rewritten);
        db.set_memory_limit(None);
        assert_eq!(contents(&mut db), before);
        drop(db);
        assert_verified(&dir.db(), "applied with a limit");
        return;
    }
    panic!("no limit was large enough");
}

#[test]
fn verification_compares_rows_schemas_and_indexes() {
    let dir = build();
    let mut db = open(&dir.db());
    db.checkpoint().unwrap();
    let layout = Layout { key: Vec::new(), profile: CompressionProfile::Balanced };
    let changes = Changes::from([("readings".to_string(), layout)]);
    // The database stands in for its own copy.
    let verify = |catalog: &Catalog| {
        let source = vacuum::Source {
            path: &db.path,
            catalog,
            hot: &db.hot_buffers,
            pool: &db.pool,
            memory: &db.memory,
            page_rows: 32,
            profile: CompressionProfile::Balanced,
            changes: Some(&changes),
        };
        vacuum::verify(&source, &db.path).map_err(|e| e.to_string())
    };
    verify(&db.catalog).unwrap();
    let t = db.find_table_idx("readings").unwrap();
    let mut catalog = (*db.catalog).clone();
    catalog.tables[t].pages[0].deleted_slots.push(31);
    assert!(verify(&catalog).unwrap_err().contains("rows of table 'readings'"));
    let mut catalog = (*db.catalog).clone();
    catalog.tables[t].schema.next_rowid += 1;
    assert!(verify(&catalog).unwrap_err().contains("schema of table 'readings'"));
    let mut catalog = (*db.catalog).clone();
    catalog.indexes[0].unique ^= true;
    assert!(verify(&catalog).unwrap_err().contains("changed"));
    catalog.indexes.pop();
    assert!(verify(&catalog).unwrap_err().contains("missing"));
}

#[test]
fn sort_files_are_predicted_only_above_the_budget() {
    let row = |i| Row { rowid: i, values: vec![Value::Integer(i), Value::Text("x".repeat(100))] };
    let sample: Vec<Row> = (0..1000).map(row).collect();
    let indexes = [(vec![0], crate::index::IndexKind::BTree)];
    let bytes = |rows, sorts| vacuum::sort_file_bytes(&Default::default(), &sample, rows, sorts, &indexes, 1);
    assert_eq!(bytes(1000, true), 0);
    // 10 million rows of about 105 bytes, and index entries of about 10.
    let (all, index) = (bytes(10_000_000, true), bytes(10_000_000, false));
    assert!((1_000_000_000..1_300_000_000).contains(&(all - index)), "{all} {index}");
    assert!((50_000_000..200_000_000).contains(&index), "{index}");
}
