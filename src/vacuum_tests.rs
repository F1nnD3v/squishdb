use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Step, BUDGET_BYTES};
use crate::types::{Error, Result, Row, Value};
use crate::{sort_rows_by_cluster, Database, DbOptions, QueryResult};

type Hook = Box<dyn FnMut(Step) -> Result<()>>;

thread_local! {
    static BUDGET: RefCell<usize> = const { RefCell::new(BUDGET_BYTES) };
    static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
}

pub(super) fn budget_bytes() -> usize {
    BUDGET.with(|b| *b.borrow())
}

pub(super) fn step(s: Step) -> Result<()> {
    HOOK.with(|h| h.borrow_mut().as_mut().map_or(Ok(()), |f| f(s)))
}

/// Runs `VACUUM` with a sort budget and a hook that sees every step.
fn vacuum_with(
    db: &mut Database,
    budget: usize,
    hook: impl FnMut(Step) -> Result<()> + 'static,
) -> Result<()> {
    BUDGET.with(|b| *b.borrow_mut() = budget);
    HOOK.with(|h| *h.borrow_mut() = Some(Box::new(hook)));
    let res = db.vacuum();
    HOOK.with(|h| *h.borrow_mut() = None);
    BUDGET.with(|b| *b.borrow_mut() = BUDGET_BYTES);
    res
}

/// A database directory that is removed on drop.
struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("squishdb-vacuum-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        TestDir(dir)
    }
    fn db(&self) -> PathBuf {
        self.0.join("t.sqdb")
    }
    fn vacuum_files(&self) -> Vec<String> {
        vacuum_files(&self.db())
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn vacuum_files(db: &Path) -> Vec<String> {
    std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains(".vacuum"))
        .collect()
}

fn open(path: &Path) -> Database {
    let opts = DbOptions {
        page_rows: 32,
        parallel_workers: 3,
        ..DbOptions::default()
    };
    Database::open_with_options(path, opts).unwrap()
}

/// Four tables with duplicate keys, NULLs, deleted slots, and rows that are only in the WAL.
fn build(path: &Path) {
    let mut db = open(path);
    db.execute(
        "CREATE TABLE clustered (k INTEGER, name TEXT, x REAL, b BLOB) CLUSTER BY (name, k);
         CREATE TABLE appended (k INTEGER, name TEXT, x REAL, b BLOB);
         CREATE TABLE rewritten (k INTEGER, name TEXT, x REAL, b BLOB);
         CREATE TABLE empty_table (k INTEGER);
         CREATE INDEX c_k ON clustered (k);
         CREATE INDEX c_kn ON clustered (name DESC, k);
         CREATE INDEX c_h ON clustered USING HASH (name);
         CREATE INDEX a_n ON appended (name);
         CREATE INDEX r_k ON rewritten USING HASH (k);",
    )
    .unwrap();
    for table in ["clustered", "appended", "rewritten"] {
        db.bulk_insert(table, rows(0, 1500)).unwrap();
        db.checkpoint().unwrap();
        db.execute(&format!("DELETE FROM {table} WHERE k < 14")).unwrap();
        // Buffered rows, deleted buffered rows, and a rowid gap.
        db.insert_batch(table, rows(5000, 40)).unwrap();
        db.execute(&format!("DELETE FROM {table} WHERE x = 5005.5")).unwrap();
    }
    // Replacement rows keep their rowids, so new pages overlap old ones.
    db.execute("UPDATE rewritten SET x = x + 0.25 WHERE k > 75").unwrap();
    db.commit_to_wal_only();
}

fn rows(from: i64, n: i64) -> Vec<Vec<Value>> {
    (from..from + n)
        .map(|i| {
            let name = match i % 11 {
                0 => Value::Null,
                m => Value::Text(format!("name-{}", (i * 7919 + m) % 23)),
            };
            let blob = match i % 13 {
                0 => Value::Null,
                m => Value::Blob(vec![i as u8; m as usize * 5]),
            };
            vec![Value::Integer(i * 31 % 97), name, Value::Real(i as f64 + 0.5), blob]
        })
        .collect()
}

impl Database {
    /// Drops the handle without the checkpoint that `Drop` would run.
    fn commit_to_wal_only(mut self) {
        self.dirty = false;
    }
}

const TABLES: [&str; 4] = ["clustered", "appended", "rewritten", "empty_table"];

fn render(rows: &[Row]) -> Vec<String> {
    let cell = |v: &Value| match v {
        Value::Real(r) => format!("Real({:x})", r.to_bits()),
        other => format!("{other:?}"),
    };
    rows.iter()
        .map(|r| format!("{} {:?}", r.rowid, r.values.iter().map(cell).collect::<Vec<_>>()))
        .collect()
}

/// What `VACUUM` produced before the external sort: a full scan and an in-memory sort.
fn expected(db: &mut Database) -> Vec<Vec<String>> {
    TABLES
        .iter()
        .map(|t| {
            let mut rows = db.scan_all(t).unwrap();
            sort_rows_by_cluster(&db.table_schema(t).unwrap().clone(), &mut rows);
            render(&rows)
        })
        .collect()
}

fn contents(db: &mut Database) -> Vec<Vec<String>> {
    TABLES.iter().map(|t| render(&db.scan_all(t).unwrap())).collect()
}

fn sorted(mut tables: Vec<Vec<String>>) -> Vec<Vec<String>> {
    tables.iter_mut().for_each(|t| t.sort());
    tables
}

/// Compares lookups that use each index with a filter over a full scan.
fn check_indexes(db: &mut Database) {
    for (table, column) in [
        ("clustered", 0),
        ("clustered", 1),
        ("appended", 1),
        ("rewritten", 0),
    ] {
        let all = db.scan_all(table).unwrap();
        for i in 0..100 {
            let (filter, key) = match column {
                0 => (format!("k = {i}"), Value::Integer(i)),
                _ => (format!("name = 'name-{i}'"), Value::Text(format!("name-{i}"))),
            };
            let mut want: Vec<Row> = all
                .iter()
                .filter(|r| r.values[column].exact_eq(&key))
                .cloned()
                .collect();
            want.sort_by_key(|r| r.rowid);
            let sql = format!("SELECT x FROM {table} WHERE {filter} ORDER BY x");
            let QueryResult::Rows { rows, .. } = db.execute(&sql).unwrap().remove(0) else {
                panic!("SELECT returned no rows result");
            };
            let mut want: Vec<f64> = want
                .iter()
                .map(|r| match r.values[2] {
                    Value::Real(x) => x,
                    ref other => panic!("unexpected {other:?}"),
                })
                .collect();
            want.sort_by(f64::total_cmp);
            let got: Vec<f64> = rows
                .iter()
                .map(|r| match r[0] {
                    Value::Real(x) => x,
                    ref other => panic!("unexpected {other:?}"),
                })
                .collect();
            assert_eq!(got, want, "{sql}");
        }
    }
}

#[test]
fn tiny_budget_matches_the_in_memory_sort() {
    let dir = TestDir::new("matches");
    let mut files = Vec::new();
    for budget in [1, 2000, 20_000, BUDGET_BYTES] {
        let _ = std::fs::remove_file(dir.db());
        build(&dir.db());
        let mut db = open(&dir.db());
        assert!(db.total_hot_rows() > 100, "the fixture needs buffered rows");
        let want = expected(&mut db);
        let steps = std::rc::Rc::new(RefCell::new((0, 0)));
        let seen = steps.clone();
        vacuum_with(&mut db, budget, move |s| {
            match s {
                Step::RunWrite => seen.borrow_mut().0 += 1,
                Step::MergeWrite => seen.borrow_mut().1 += 1,
                Step::Built => {}
            }
            Ok(())
        })
        .unwrap();
        let (runs, merges) = *steps.borrow();
        assert_eq!(runs > 0, budget < BUDGET_BYTES, "budget {budget}");
        assert_eq!(merges > 0, budget < BUDGET_BYTES, "budget {budget}: {merges} merge writes");

        assert_eq!(contents(&mut db), want, "budget {budget}");
        check_indexes(&mut db);
        drop(db);
        assert_eq!(dir.vacuum_files(), Vec::<String>::new());
        let mut db = open(&dir.db());
        assert_eq!(contents(&mut db), want, "budget {budget} after reopen");
        check_indexes(&mut db);
        drop(db);
        files.push(std::fs::read(dir.db()).unwrap());
    }
    // The budget changes only the way to the result, never the file.
    assert!(files.windows(2).all(|w| w[0] == w[1]));
}

#[test]
fn small_budget_needs_several_merge_passes() {
    let dir = TestDir::new("passes");
    let mut db = open(&dir.db());
    db.execute("CREATE TABLE t (k INTEGER, pad TEXT) CLUSTER BY (k)").unwrap();
    let row = |i: i64| vec![Value::Integer(i * 7919 % 1009), Value::Text("x".repeat(50))];
    db.bulk_insert("t", (0..4000).map(row).collect()).unwrap();
    let mut want = db.scan_all("t").unwrap();
    sort_rows_by_cluster(&db.table_schema("t").unwrap().clone(), &mut want);

    let path = dir.db();
    let highest = std::rc::Rc::new(RefCell::new(0));
    let seen = highest.clone();
    vacuum_with(&mut db, 4096, move |_| {
        // Without an index, file 0 holds the first runs and each pass creates the next file.
        for name in vacuum_files(&path) {
            if let Some((_, n)) = name.split_once(".vacuum-sort-") {
                let n = n.parse::<i32>().unwrap();
                seen.replace_with(|h| n.max(*h));
            }
        }
        Ok(())
    })
    .unwrap();
    assert!(*highest.borrow() >= 2, "{} merge passes", highest.borrow());
    assert_eq!(render(&db.scan_all("t").unwrap()), render(&want));
}

#[test]
fn rows_larger_than_the_budget_survive() {
    let dir = TestDir::new("blob");
    let mut db = open(&dir.db());
    db.execute(
        "CREATE TABLE t (k INTEGER, b BLOB, s TEXT) CLUSTER BY (k);
         CREATE INDEX t_s ON t (s);",
    )
    .unwrap();
    let long = |i: i64| Value::Text(format!("{i:03}{}", "s".repeat(3000)));
    let row = |i: i64| {
        let size = if i % 25 == 0 { 3_000_000 } else { 10 };
        vec![Value::Integer(-i), Value::Blob(vec![i as u8; size]), long(i)]
    };
    db.bulk_insert("t", (0..100).map(row).collect()).unwrap();
    vacuum_with(&mut db, 64 * 1024, |_| Ok(())).unwrap();
    drop(db);
    let mut db = open(&dir.db());
    let got = db.scan_all("t").unwrap();
    assert_eq!(got.len(), 100);
    for (r, i) in got.iter().zip((0..100).rev()) {
        assert!(r.values.iter().zip(row(i)).all(|(a, b)| a.exact_eq(&b)), "row {i}");
    }
    let Value::Text(key) = long(50) else { unreachable!() };
    let sql = format!("SELECT k FROM t WHERE s = '{key}'");
    let QueryResult::Rows { rows, .. } = db.execute(&sql).unwrap().remove(0) else {
        panic!("SELECT returned no rows result");
    };
    assert!(rows.len() == 1 && rows[0][0].exact_eq(&Value::Integer(-50)));
}

/// Steps of one `VACUUM` of the fixture with the budget that the failure tests use.
fn all_steps(dir: &TestDir) -> Vec<Step> {
    build(&dir.db());
    let steps = std::rc::Rc::new(RefCell::new(Vec::new()));
    let seen = steps.clone();
    let mut db = open(&dir.db());
    vacuum_with(&mut db, FAIL_BUDGET, move |s| {
        seen.borrow_mut().push(s);
        Ok(())
    })
    .unwrap();
    drop(db);
    let _ = std::fs::remove_file(dir.db());
    steps.take()
}

const FAIL_BUDGET: usize = 2000;

/// The first, a middle, and the last occurrence of each step.
fn sample_steps(steps: &[Step]) -> Vec<usize> {
    let mut picks = Vec::new();
    for kind in [Step::RunWrite, Step::MergeWrite, Step::Built] {
        let at: Vec<usize> = (0..steps.len()).filter(|&i| steps[i] == kind).collect();
        assert!(!at.is_empty(), "{kind:?} never ran");
        picks.extend([at[0], at[at.len() / 2], at[at.len() - 1]]);
    }
    picks.dedup();
    picks
}

#[test]
fn a_failed_step_keeps_the_old_database() {
    let dir = TestDir::new("errors");
    for n in sample_steps(&all_steps(&dir)) {
        build(&dir.db());
        let mut db = open(&dir.db());
        let before = contents(&mut db);
        let after = expected(&mut db);
        let mut count = 0;
        let res = vacuum_with(&mut db, FAIL_BUDGET, move |_| {
            count += 1;
            match count > n {
                true => Err(Error::Io(std::io::Error::other("injected"))),
                false => Ok(()),
            }
        });
        assert!(res.unwrap_err().to_string().contains("injected"));
        assert_eq!(dir.vacuum_files(), Vec::<String>::new(), "step {n}");
        assert_eq!(contents(&mut db), before, "step {n}");
        // The handle still accepts commits and a later VACUUM.
        db.execute("INSERT INTO empty_table VALUES (1); DELETE FROM empty_table;").unwrap();
        db.commit_to_wal_only();
        let mut db = open(&dir.db());
        assert_eq!(contents(&mut db), before, "step {n} after reopen");
        vacuum_with(&mut db, FAIL_BUDGET, |_| Ok(())).unwrap();
        assert_eq!(contents(&mut db), after, "step {n} after a second VACUUM");
        check_indexes(&mut db);
        drop(db);
        std::fs::remove_file(dir.db()).unwrap();
    }
}

#[test]
#[cfg(unix)]
fn a_failed_replacement_keeps_the_old_database() {
    let dir = TestDir::new("replace");
    build(&dir.db());
    let mut db = open(&dir.db());
    let before = contents(&mut db);
    let temp = PathBuf::from(format!("{}.vacuum", dir.db().display()));
    // The rename has no source file left.
    let res = vacuum_with(&mut db, FAIL_BUDGET, move |s| {
        if s == Step::Built {
            std::fs::remove_file(&temp).unwrap();
        }
        Ok(())
    });
    assert!(matches!(res, Err(Error::Io(_))));
    assert_eq!(contents(&mut db), before);
    db.commit_to_wal_only();
    assert_eq!(contents(&mut open(&dir.db())), before);
}

#[test]
fn a_damaged_sort_file_fails_the_vacuum() {
    let dir = TestDir::new("damage");
    build(&dir.db());
    let mut db = open(&dir.db());
    let before = contents(&mut db);
    let path = dir.db();
    let mut done = false;
    let res = vacuum_with(&mut db, FAIL_BUDGET, move |s| {
        if s == Step::MergeWrite && !done {
            done = true;
            for name in vacuum_files(&path).iter().filter(|n| n.contains("-sort-")) {
                let file = path.with_file_name(name);
                let mut bytes = std::fs::read(&file).unwrap();
                if let Some(last) = bytes.last_mut() {
                    *last ^= 1;
                    std::fs::write(&file, bytes).unwrap();
                }
            }
        }
        Ok(())
    });
    assert!(matches!(res, Err(Error::Corruption(_))), "{res:?}");
    assert_eq!(contents(&mut db), before);
    assert_eq!(dir.vacuum_files(), Vec::<String>::new());
}

/// Child process of `a_killed_vacuum_loses_nothing`. Does nothing in a normal test run.
#[test]
fn killed_vacuum_child() {
    let Ok(path) = std::env::var("SQUISHDB_VACUUM_KILL_DB") else {
        return;
    };
    let n: usize = std::env::var("SQUISHDB_VACUUM_KILL_STEP").unwrap().parse().unwrap();
    let mut db = open(Path::new(&path));
    let mut count = 0;
    let _ = vacuum_with(&mut db, FAIL_BUDGET, move |_| {
        count += 1;
        if count > n {
            std::process::abort();
        }
        Ok(())
    });
    unreachable!("step {n} did not run");
}

#[test]
fn a_killed_vacuum_loses_nothing() {
    let dir = TestDir::new("kill");
    let foreign = dir.0.join("t.sqdb.vacuum-sort-keep");
    for n in sample_steps(&all_steps(&dir)) {
        build(&dir.db());
        std::fs::write(&foreign, b"not a sort file").unwrap();
        let mut db = open(&dir.db());
        let before = contents(&mut db);
        let after = expected(&mut db);
        db.commit_to_wal_only();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "vacuum::tests::killed_vacuum_child", "--nocapture"])
            .env("SQUISHDB_VACUUM_KILL_DB", dir.db())
            .env("SQUISHDB_VACUUM_KILL_STEP", n.to_string())
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stderr).contains("did not run"));
        assert!(dir.vacuum_files().len() > 1, "step {n} left no temporary file");

        let mut db = open(&dir.db());
        assert_eq!(contents(&mut db), before, "step {n}");
        db.vacuum().unwrap();
        assert_eq!(contents(&mut db), after, "step {n}");
        check_indexes(&mut db);
        drop(db);
        assert_eq!(dir.vacuum_files(), ["t.sqdb.vacuum-sort-keep"], "step {n}");
        std::fs::remove_file(dir.db()).unwrap();
    }
}

#[test]
fn a_kill_before_the_wal_reset_opens_the_new_database() {
    let dir = TestDir::new("stale-wal");
    build(&dir.db());
    let wal = PathBuf::from(format!("{}-wal", dir.db().display()));
    let old_wal = std::fs::read(&wal).unwrap();
    assert!(!old_wal.is_empty());
    let mut db = open(&dir.db());
    let after = expected(&mut db);
    vacuum_with(&mut db, FAIL_BUDGET, |_| Ok(())).unwrap();
    db.commit_to_wal_only();
    // A kill between the rename and the WAL truncate leaves the old WAL next to the new file.
    std::fs::write(&wal, old_wal).unwrap();
    let mut db = open(&dir.db());
    assert_eq!(contents(&mut db), after);
    assert_eq!(sorted(contents(&mut db)), sorted(after));
    check_indexes(&mut db);
}
