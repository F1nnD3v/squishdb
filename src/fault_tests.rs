//! Deterministic storage-fault tests. `docs/DURABILITY.md` holds the contract they check.
//!
//! A seed builds a list of operations. The sweep runs the list once to count the
//! persistence boundaries it crosses, then runs it again for each boundary with
//! one injected failure. An oracle outside the database keeps the IDs of the
//! committed operations and the rows they must produce. A failing case prints a
//! line such as
//!
//!   seed=1 sync=true mvcc=false boundary=17 (WalSync) phase=After sticky=true
//!
//! Replay only that case, or run other seeds:
//!   SQUISHDB_FAULT_SEED=1 SQUISHDB_FAULT_BOUNDARY=17 cargo test --lib fault_tests
//!
//! Copies of the files taken at a boundary show what a killed process leaves
//! behind. They include unsynced writes, so they do not simulate power loss.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::fault::{self, Phase, Point};
use crate::pax::CompressionProfile;
use crate::storage::StorageFile;
use crate::types::{Error, Result, Value};
use crate::{Database, DbOptions, MvccConnection, QueryResult, SharedDatabase};

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

const SENTINEL: &str = "db.sqdb.user-file";

/// A new directory that only this test uses.
struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("squishdb_fault_{}_{t}_{n}", std::process::id()));
        // `create_dir` fails if the path exists, so the test never adopts a foreign directory.
        std::fs::create_dir(&p).unwrap();
        TestDir(p)
    }

    fn db(&self) -> PathBuf {
        self.0.join("db.sqdb")
    }

    fn copy_of(db: &Path) -> Self {
        let d = TestDir::new();
        for suffix in ["", "-wal", "-mvcc.log"] {
            let src = with_suffix(db, suffix);
            if src.exists() {
                std::fs::copy(&src, with_suffix(&d.db(), suffix)).unwrap();
            }
        }
        d
    }

    fn assert_only_database_files(&self, ctx: &str) {
        for e in std::fs::read_dir(&self.0).unwrap() {
            let name = e.unwrap().file_name().into_string().unwrap();
            let known = [
                "db.sqdb",
                "db.sqdb-wal",
                "db.sqdb.lock",
                "db.sqdb-mvcc.log",
                "db.sqdb-mvcc.commit.lock",
                "db.sqdb-mvcc.snap.lock",
                SENTINEL,
            ];
            // Security software on Windows may copy a file that a program empties, for example the
            // WAL to DB.SQDB-WAL.tmp, and delete the copy right after. SquishDB writes lower case.
            let copy = cfg!(windows) && name.starts_with("DB.SQDB") && name.ends_with(".tmp");
            assert!(copy || known.contains(&name.as_str()), "{ctx}: left {name} behind");
        }
        let kept = std::fs::read(self.0.join(SENTINEL)).unwrap();
        assert_eq!(kept, b"untouched", "{ctx}: changed a user file");
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn with_suffix(db: &Path, suffix: &str) -> PathBuf {
    let mut os = db.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn opts(sync_wal: bool) -> DbOptions {
    DbOptions {
        page_rows: 4,
        auto_checkpoint_rows: 24,
        parallel_workers: 1,
        sync_wal,
        compression: CompressionProfile::None,
        ..DbOptions::default()
    }
}

fn disk_error() -> io::Error {
    io::Error::new(io::ErrorKind::StorageFull, "injected storage fault")
}

// ---------------------------------------------------------------------------
// Oracle
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq)]
struct Model {
    acct: BTreeMap<i64, (i64, String)>,
    item: BTreeSet<(i64, i64)>,
    /// Sorted, with duplicates kept, so a frame replayed twice is visible.
    log: Vec<(i64, i64)>,
    txs: BTreeSet<i64>,
    extra: bool,
    tag: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Insert,
    Tx,
    Update,
    MoveKey,
    DeleteLog,
    Cascade,
    ToggleIndex,
    ToggleExtra,
    ToggleTag,
    Checkpoint,
    Vacuum,
}

const SETUP: &str = "
    CREATE TABLE acct (id INTEGER PRIMARY KEY, v INTEGER CHECK (v >= 0), u TEXT UNIQUE);
    CREATE TABLE item (id INTEGER PRIMARY KEY, acct INTEGER REFERENCES acct(id) ON DELETE CASCADE);
    CREATE TABLE log (k INTEGER, i INTEGER);
    CREATE TABLE txs (k INTEGER PRIMARY KEY);
    CREATE INDEX ix_v ON acct (v);
    INSERT INTO acct VALUES (1, 1, 'one'), (2, 2, 'two'), (3, 3, 'three');
    INSERT INTO item VALUES (2, 2), (3, 3);
    INSERT INTO log (k, i) VALUES (0, 0), (0, 1);";

fn initial_model() -> Model {
    Model {
        acct: [(1, "one"), (2, "two"), (3, "three")]
            .into_iter()
            .map(|(i, u)| (i, (i, u.to_string())))
            .collect(),
        item: [(2, 2), (3, 3)].into(),
        log: vec![(0, 0), (0, 1)],
        ..Model::default()
    }
}

impl Model {
    /// Returns the SQL for operation `k` and the state after it commits.
    fn next(&self, op: Op, k: i64, has_index: bool) -> (String, Model) {
        let mut m = self.clone();
        let id = k * 10;
        let u = |i: i64| format!("u{i}");
        let sql = match op {
            Op::Insert => {
                m.acct.insert(id, (k, u(id)));
                m.acct.insert(id + 1, (k, u(id + 1)));
                format!("INSERT INTO acct VALUES ({id}, {k}, 'u{id}'), ({0}, {k}, 'u{0}');", id + 1)
            }
            Op::Tx => {
                for i in id..id + 3 {
                    m.acct.insert(i, (k, u(i)));
                }
                m.item.insert((id, id));
                m.log.extend([(k, 0), (k, 1)]);
                m.acct.get_mut(&1).unwrap().0 += 1;
                m.txs.insert(k);
                format!(
                    "BEGIN; INSERT INTO acct VALUES ({id}, {k}, 'u{id}'), ({a}, {k}, 'u{a}'), ({b}, {k}, 'u{b}');
                     INSERT INTO item VALUES ({id}, {id});
                     INSERT INTO log (k, i) VALUES ({k}, 0), ({k}, 1);
                     UPDATE acct SET v = v + 1 WHERE id = 1;
                     INSERT INTO txs VALUES ({k}); COMMIT;",
                    a = id + 1,
                    b = id + 2
                )
            }
            Op::Update => {
                for (_, r) in m.acct.iter_mut() {
                    r.0 += 5;
                }
                "UPDATE acct SET v = v + 5;".into()
            }
            Op::MoveKey => {
                let old = m.txs.pop_first();
                m.txs.extend(old.map(|t| t + 1000));
                format!("UPDATE txs SET k = k + 1000 WHERE k = {};", old.unwrap_or(-1))
            }
            Op::DeleteLog => {
                let old = m.log.first().map_or(-1, |r| r.0);
                m.log.retain(|r| r.0 != old);
                format!("DELETE FROM log WHERE k = {old};")
            }
            Op::Cascade => {
                let target = m.item.pop_first().map_or(-1, |r| r.1);
                m.acct.remove(&target);
                format!("DELETE FROM acct WHERE id = {target};")
            }
            Op::ToggleIndex if has_index => "DROP INDEX ix_v;".into(),
            Op::ToggleIndex => "CREATE INDEX ix_v ON acct (v);".into(),
            Op::ToggleExtra => {
                m.extra = !m.extra;
                if m.extra { "CREATE TABLE extra (a INTEGER);" } else { "DROP TABLE extra;" }.into()
            }
            Op::ToggleTag => {
                m.tag = !m.tag;
                if m.tag {
                    "ALTER TABLE log ADD COLUMN tag INTEGER DEFAULT 7;"
                } else {
                    "ALTER TABLE log DROP COLUMN tag;"
                }
                .into()
            }
            Op::Checkpoint => "CHECKPOINT;".into(),
            Op::Vacuum => "VACUUM;".into(),
        };
        m.log.sort_unstable();
        (sql, m)
    }
}

fn schedule(seed: u64) -> Vec<Op> {
    use Op::*;
    let mut ops = vec![
        Tx, Tx, Insert, Update, MoveKey, DeleteLog, Cascade, ToggleIndex, ToggleExtra, ToggleTag,
        Checkpoint, Vacuum, Tx, Update, Insert, Cascade, DeleteLog, ToggleIndex, ToggleExtra,
        ToggleTag, Checkpoint, Tx,
    ];
    let mut s = seed;
    for i in (1..ops.len()).rev() {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = (s ^ (s >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        ops.swap(i, ((z ^ (z >> 31)) % (i as u64 + 1)) as usize);
    }
    ops
}

fn seeds(default: &[u64]) -> Vec<u64> {
    match std::env::var("SQUISHDB_FAULT_SEED") {
        Ok(s) => vec![s.parse().expect("SQUISHDB_FAULT_SEED")],
        Err(_) => default.to_vec(),
    }
}

// ---------------------------------------------------------------------------
// Reading a database back
// ---------------------------------------------------------------------------

type Exec<'a> = &'a mut dyn FnMut(&str) -> Result<Vec<QueryResult>>;

fn ints(exec: Exec, sql: &str) -> Result<Vec<Vec<Value>>> {
    for r in exec(sql)? {
        if let QueryResult::Rows { rows, .. } = r {
            return Ok(rows);
        }
    }
    panic!("no rows for {sql}")
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        other => panic!("expected an integer, got {other:?}"),
    }
}

fn observe(exec: Exec) -> Model {
    let mut m = Model::default();
    // One transaction, so MVCC reads everything from one snapshot.
    exec("BEGIN;").unwrap();
    let rows = ints(exec, "SELECT id, v, u FROM acct;").unwrap();
    let n = rows.len();
    for r in rows {
        let Value::Text(u) = &r[2] else { panic!("bad row {r:?}") };
        m.acct.insert(int(&r[0]), (int(&r[1]), u.to_string()));
    }
    assert_eq!(m.acct.len(), n, "duplicate primary keys in acct");
    let rows = ints(exec, "SELECT id, acct FROM item;").unwrap();
    let n = rows.len();
    m.item = rows.iter().map(|r| (int(&r[0]), int(&r[1]))).collect();
    assert_eq!(m.item.len(), n, "duplicate rows in item");
    m.log = ints(exec, "SELECT k, i FROM log;")
        .unwrap()
        .iter()
        .map(|r| (int(&r[0]), int(&r[1])))
        .collect();
    m.log.sort_unstable();
    m.txs = ints(exec, "SELECT k FROM txs;").unwrap().iter().map(|r| int(&r[0])).collect();
    m.extra = exec("SELECT a FROM extra;").is_ok();
    m.tag = exec("SELECT tag FROM log;").is_ok();
    // An indexed lookup and a full scan must return the same rows.
    let keys: Vec<i64> = m.acct.values().map(|r| r.0).collect::<BTreeSet<_>>().into_iter().collect();
    for v in [keys[0], keys[keys.len() / 2], keys[keys.len() - 1]] {
        let want: Vec<i64> = m.acct.iter().filter(|(_, r)| r.0 == v).map(|(i, _)| *i).collect();
        let mut got: Vec<i64> = ints(exec, &format!("SELECT id FROM acct WHERE v = {v};"))
            .unwrap()
            .iter()
            .map(|r| int(&r[0]))
            .collect();
        got.sort_unstable();
        assert_eq!(got, want, "lookup of v = {v} disagrees with the scan");
    }
    exec("ROLLBACK;").unwrap();
    m
}

fn assert_constraints(exec: Exec, ctx: &str) {
    for sql in [
        "INSERT INTO acct VALUES (1, 0, 'dup-pk');",
        "INSERT INTO acct VALUES (900000, 0, 'one');",
        "INSERT INTO acct VALUES (900000, -1, 'neg');",
        "INSERT INTO item VALUES (900000, 900000);",
    ] {
        assert!(exec(sql).is_err(), "{ctx}: accepted {sql}");
    }
}

/// Opens a copy of the files twice, writes, and opens it again.
/// Returns the state it recovered, which must be one of `legal`.
fn verify_copy(copy: &TestDir, legal: &[Model], mvcc: bool, ctx: &str) -> Model {
    std::fs::write(copy.0.join(SENTINEL), b"untouched").unwrap();
    let db = copy.db();
    let mut gen = StorageFile::read_latest_generation(&db).unwrap_or_else(|e| panic!("{ctx}: {e}"));
    let mut version = 0;
    let mut model: Option<Model> = None;
    for pass in 0..4 {
        let ctx = format!("{ctx}, open {}", pass + 1);
        let mut run = |exec: Exec| {
            let mut got = observe(exec);
            match &model {
                None => assert!(
                    legal.contains(&got),
                    "{ctx}: illegal state\n got {got:?}\nlegal {legal:?}"
                ),
                Some(m) => assert_eq!(&got, m, "{ctx}: state changed between opens"),
            }
            if pass == 0 {
                model = Some(got);
                return;
            }
            assert_constraints(exec, &ctx);
            let (sql, next) = got.next(Op::Tx, 5000 + pass, false);
            exec(&sql).unwrap_or_else(|e| panic!("{ctx}: write after recovery failed: {e}"));
            got = observe(exec);
            assert_eq!(got, next, "{ctx}: write after recovery");
            model = Some(next);
        };
        // The last open uses the single-writer engine for MVCC files too.
        if mvcc && pass < 3 {
            let s = SharedDatabase::open_with_options(&db, opts(false))
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
            assert!(s.committed_version() >= version, "{ctx}: MVCC version went back");
            let mut c = s.connect();
            run(&mut |q| c.execute(q));
            version = s.committed_version();
        } else {
            let mut d = Database::open_with_options(&db, opts(false))
                .unwrap_or_else(|e| panic!("{ctx}: {e}"));
            run(&mut |q| d.execute(q));
        }
        let g = StorageFile::read_latest_generation(&db).unwrap();
        assert!(g >= gen, "{ctx}: generation went from {gen} to {g}");
        gen = g;
    }
    copy.assert_only_database_files(ctx);
    // The caller compares against the state before this function wrote to the copy.
    let mut m = model.unwrap();
    for pass in 1..4 {
        let id = (5000 + pass) * 10;
        for i in id..id + 3 {
            m.acct.remove(&i);
        }
        m.item.remove(&(id, id));
        m.log.retain(|r| r.0 != 5000 + pass);
        m.txs.remove(&(5000 + pass));
        m.acct.get_mut(&1).unwrap().0 -= 1;
    }
    m
}

// ---------------------------------------------------------------------------
// Sweep
// ---------------------------------------------------------------------------

/// One single-writer handle, or two MVCC handles that lock each other like two processes.
struct Live {
    path: PathBuf,
    sync: bool,
    single: Option<Database>,
    shared: Vec<SharedDatabase>,
    versions: Vec<u64>,
}

impl Live {
    fn open(path: &Path, sync: bool, mvcc: bool) -> Self {
        let mut l = Live {
            path: path.to_path_buf(),
            sync,
            single: None,
            shared: Vec::new(),
            versions: vec![0; 2],
        };
        if mvcc {
            for _ in 0..2 {
                l.shared.push(SharedDatabase::open_with_options(path, opts(sync)).unwrap());
            }
        } else {
            l.single = Some(Database::open_with_options(path, opts(sync)).unwrap());
        }
        l
    }

    fn exec(&mut self, k: i64, sql: &str) -> Result<()> {
        match &mut self.single {
            Some(d) => d.execute(sql),
            None => self.shared[k as usize % 2].connect().execute(sql),
        }
        .map(|_| ())
    }

    fn has_index(&self) -> bool {
        // Both engines show the index name in the plan.
        match &self.single {
            Some(d) => d.index_names().iter().any(|i| i == "ix_v"),
            None => {
                let mut c = self.shared[0].connect();
                let plan = c.execute("EXPLAIN SELECT id FROM acct WHERE v = 1;").unwrap();
                format!("{plan:?}").contains("ix_v")
            }
        }
    }

    /// Every handle must agree on one state.
    fn observe(&mut self, ctx: &str) -> Model {
        if let Some(d) = &mut self.single {
            return observe(&mut |q| d.execute(q));
        }
        let mut seen = Vec::new();
        for (i, s) in self.shared.iter().enumerate() {
            let mut c = s.connect_readonly();
            seen.push(observe(&mut |q| c.execute(q)));
            let v = s.committed_version();
            assert!(v >= self.versions[i], "{ctx}: MVCC version went back");
            self.versions[i] = v;
        }
        assert_eq!(seen[0], seen[1], "{ctx}: the two MVCC handles disagree");
        seen.pop().unwrap()
    }

    fn rival(&self, k: i64) -> Option<MvccConnection> {
        let mut c = self.shared.get((k as usize + 1) % 2)?.connect();
        c.execute("BEGIN; UPDATE acct SET v = v + 1000 WHERE id = 1;").unwrap();
        Some(c)
    }

    fn reopen(&mut self) {
        let (path, sync) = (self.path.clone(), self.sync);
        self.single = None;
        *self = Live::open(&path, sync, false);
    }
}

fn template(sync: bool) -> TestDir {
    let d = TestDir::new();
    let mut db = Database::open_with_options(d.db(), opts(sync)).unwrap();
    db.execute(SETUP).unwrap();
    drop(db);
    d
}

#[derive(Clone, Copy, Debug)]
struct Fault {
    boundary: usize,
    phase: Phase,
    /// Every later boundary in the same operation fails too.
    sticky: bool,
}

/// Skips real fsyncs outside the injected operation. A process-level test cannot observe them.
fn without_fsync<T>(f: impl FnOnce() -> T) -> T {
    fault::with(Rc::new(|_, _| Ok(())), f)
}

fn run_case(tpl: &TestDir, seed: u64, sync: bool, mvcc: bool, fault: Option<Fault>) -> Vec<Point> {
    let dir = TestDir::copy_of(&tpl.db());
    std::fs::write(dir.0.join(SENTINEL), b"untouched").unwrap();
    let mut live = Live::open(&dir.db(), sync, mvcc);
    let mut model = initial_model();
    let points = Rc::new(RefCell::new(Vec::<Point>::new()));
    let fired = Rc::new(Cell::new(None::<Point>));
    // The other legal state on disk after the last operation, if its outcome is unknown.
    let mut in_doubt = None;

    for (step, op) in schedule(seed).into_iter().enumerate() {
        let k = step as i64 + 1;
        let already = fired.get().is_some();
        let (sql, next) = model.next(op, k, op == Op::ToggleIndex && live.has_index());
        let maintenance = matches!(op, Op::Checkpoint | Op::Vacuum);
        let rival = if maintenance { None } else { live.rival(k) };

        let handler: fault::Handler = {
            let (points, fired) = (points.clone(), fired.clone());
            Rc::new(move |p, phase| {
                if phase == Phase::Before {
                    points.borrow_mut().push(p);
                }
                let Some(f) = fault.filter(|_| !already) else { return Ok(()) };
                // A rename hook contains a directory sync hook, so look up this point by name.
                let here = points.borrow().iter().rposition(|q| *q == p).unwrap();
                if fired.get().is_none() && here == f.boundary && phase == f.phase {
                    fired.set(Some(p));
                    return Err(disk_error());
                }
                if f.sticky && fired.get().is_some() {
                    return Err(disk_error());
                }
                Ok(())
            })
        };
        let res = fault::with(handler, || live.exec(k, &sql));
        let hit = fired.get().filter(|_| !already);
        let ctx = format!(
            "seed={seed} sync={sync} mvcc={mvcc} boundary={} ({:?}) phase={:?} sticky={} op #{k} {op:?} -> {:?}",
            fault.map_or(-1, |f| f.boundary as i64),
            fired.get(),
            fault.map(|f| f.phase),
            fault.is_some_and(|f| f.sticky),
            res.as_ref().map_err(|e| e.to_string()),
        );
        if hit.is_none() {
            res.as_ref().unwrap_or_else(|e| panic!("{ctx}: failed without a new fault: {e}"));
        }
        let legal = match &res {
            Ok(()) => vec![next.clone()],
            Err(e) if e.is_commit_outcome_unknown() => vec![model.clone(), next.clone()],
            Err(_) => vec![model.clone()],
        };
        if hit.is_some() {
            // The process dies right after the caller sees the result.
            verify_copy(&TestDir::copy_of(&live.path), &legal, mvcc, &format!("{ctx}, crash"));
        }
        if hit.is_some() && live.single.as_ref().is_some_and(|d| d.needs_reopen()) {
            let write = live.exec(k, "INSERT INTO log (k, i) VALUES (-5, 0);");
            assert!(write.is_err(), "{ctx}: a stopped handle accepted a write");
            live.reopen();
        }
        if fault.is_some() && fired.get().is_none() {
            // Same prefix as the run without a fault, which checks every state.
            model = next;
            if rival.is_some_and(|mut c| c.commit().is_ok()) {
                model.acct.get_mut(&1).unwrap().0 += 1000;
            }
            continue;
        }
        let mut seen = live.observe(&ctx);
        assert!(legal.contains(&seen), "{ctx}: live state\n got {seen:?}\nlegal {legal:?}");
        let persisted = seen == next && (next != model || res.is_ok());
        in_doubt = legal.into_iter().find(|m| *m != seen);
        if let Some(mut c) = rival {
            // `id = 1` for the first two, DDL on the same table for the third.
            // `DROP INDEX` and `DROP COLUMN` conflict with every concurrent write.
            let may_conflict = op == Op::ToggleTag;
            let overlaps = matches!(op, Op::Tx | Op::Update | Op::ToggleIndex);
            match c.commit() {
                Ok(()) => {
                    assert!(!(persisted && overlaps), "{ctx}: missed a write conflict");
                    seen.acct.get_mut(&1).unwrap().0 += 1000;
                }
                Err(Error::Busy(_)) => {
                    assert!(hit.is_some() || overlaps || may_conflict, "{ctx}: false conflict")
                }
                Err(e) => panic!("{ctx}: rival failed: {e}"),
            }
            assert_eq!(live.observe(&ctx), seen, "{ctx}: after the rival commit");
        }
        model = seen;
    }
    let ctx = format!("seed={seed} sync={sync} mvcc={mvcc} fault={fault:?} ({:?}) at the end", fired.get());
    let legal: Vec<Model> = [Some(model.clone()), in_doubt].into_iter().flatten().collect();
    verify_copy(&TestDir::copy_of(&live.path), &legal, mvcc, &format!("{ctx}, crash"));
    drop(live);
    verify_copy(&TestDir::copy_of(&dir.db()), &[model], mvcc, &format!("{ctx}, clean close"));
    dir.assert_only_database_files(&ctx);
    if let Some(f) = fault {
        assert!(fired.get().is_some(), "{ctx}: boundary {} did not fire", f.boundary);
    }
    let out = points.borrow().clone();
    out
}

fn is_write(p: Point) -> bool {
    use Point::*;
    matches!(p, WalAppend | PageWrite | CatalogWrite | SuperblockWrite | HeaderWrite | MvccLogWrite)
}

fn sweep(sync: bool, mvcc: bool, sticky: bool) {
    let only: Option<usize> = std::env::var("SQUISHDB_FAULT_BOUNDARY").ok().map(|v| v.parse().unwrap());
    let tpl = template(sync);
    for seed in seeds(&[1]) {
        let points = without_fsync(|| run_case(&tpl, seed, sync, mvcc, None));
        let mut failures = Vec::new();
        for (boundary, &p) in points.iter().enumerate() {
            if only.is_some_and(|b| b != boundary) {
                continue;
            }
            for phase in [Phase::Before, Phase::Half, Phase::After] {
                if phase == Phase::Half && !is_write(p) {
                    continue;
                }
                let f = Fault { boundary, phase, sticky };
                let run = std::panic::AssertUnwindSafe(|| {
                    without_fsync(|| run_case(&tpl, seed, sync, mvcc, Some(f)))
                });
                if let Err(e) = std::panic::catch_unwind(run) {
                    let msg = e
                        .downcast_ref::<String>()
                        .cloned()
                        .unwrap_or_else(|| "panic without a message".into());
                    failures.push(format!("[{p:?} {phase:?}] {msg}"));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "seed {seed}: {} failing cases over {} boundaries\n{}",
            failures.len(),
            points.len(),
            failures.join("\n")
        );
    }
}

#[test]
fn single_writer_survives_one_failure() {
    sweep(false, false, false);
}

#[test]
fn single_writer_survives_one_failure_sync_wal() {
    sweep(true, false, false);
}

#[test]
fn single_writer_survives_failing_disk() {
    sweep(false, false, true);
}

#[test]
fn single_writer_survives_failing_disk_sync_wal() {
    sweep(true, false, true);
}

#[test]
fn two_mvcc_handles_survive_one_failure() {
    sweep(false, true, false);
}

#[test]
fn two_mvcc_handles_survive_one_failure_sync_wal() {
    sweep(true, true, false);
}

#[test]
fn two_mvcc_handles_survive_failing_disk() {
    sweep(false, true, true);
}

#[test]
fn two_mvcc_handles_survive_failing_disk_sync_wal() {
    sweep(true, true, true);
}

/// Copies the files before, inside, and after every boundary of a run without
/// failures. Each copy is what a process killed at that point leaves behind.
fn interruption_sweep(seed: u64, mvcc: bool) {
    let tpl = template(true);
    let dir = TestDir::copy_of(&tpl.db());
    let mut live = Live::open(&dir.db(), true, mvcc);
    let mut model = initial_model();
    for (step, op) in schedule(seed).into_iter().enumerate() {
        let k = step as i64 + 1;
        let (sql, next) = model.next(op, k, live.has_index());
        let copies = Rc::new(RefCell::new(Vec::new()));
        let handler: fault::Handler = {
            let (copies, path) = (copies.clone(), dir.db());
            Rc::new(move |p, phase| {
                copies.borrow_mut().push((p, phase, TestDir::copy_of(&path)));
                Ok(())
            })
        };
        fault::with(handler, || live.exec(k, &sql)).unwrap();
        let mut committed = false;
        for (i, (p, phase, copy)) in copies.take().into_iter().enumerate() {
            let ctx = format!("seed={seed} mvcc={mvcc} op #{k} {op:?} killed at {p:?} {phase:?} ({i})");
            let legal = if committed { vec![next.clone()] } else { vec![model.clone(), next.clone()] };
            let got = verify_copy(&copy, &legal, mvcc, &ctx);
            // Once one copy holds the commit, every later copy must hold it.
            committed |= got == next;
        }
        assert!(committed, "seed={seed} op #{k} {op:?} returned Ok before its commit was on disk");
        model = next;
    }
}

#[test]
fn single_writer_interrupted_at_every_boundary() {
    for seed in seeds(&[1, 2]) {
        without_fsync(|| interruption_sweep(seed, false));
    }
}

#[test]
fn mvcc_interrupted_at_every_boundary() {
    for seed in seeds(&[1, 2]) {
        without_fsync(|| interruption_sweep(seed, true));
    }
}

// ---------------------------------------------------------------------------
// Single boundaries that the sweep does not reach
// ---------------------------------------------------------------------------

/// Fails every hit of `point`.
fn fail_at(point: Point) -> fault::Handler {
    Rc::new(move |p, phase| {
        if p == point && phase == Phase::Before {
            Err(disk_error())
        } else {
            Ok(())
        }
    })
}

fn count(exec: Exec, table: &str) -> i64 {
    int(&ints(exec, &format!("SELECT COUNT(*) FROM {table};")).unwrap()[0][0])
}

#[test]
fn new_database_survives_failed_or_interrupted_creation() {
    let reopen = |dir: &TestDir, ctx: &str| {
        for pass in 0..2 {
            let mut db = Database::open_with_options(dir.db(), opts(true))
                .unwrap_or_else(|e| panic!("{ctx}, open {pass}: {e}"));
            assert_eq!(db.table_names().len(), pass, "{ctx}");
            db.execute(&format!("CREATE TABLE t{pass} (a INTEGER); INSERT INTO t{pass} VALUES (1);"))
                .unwrap();
        }
    };
    let dir = TestDir::new();
    let copies = Rc::new(RefCell::new(Vec::new()));
    let handler: fault::Handler = {
        let (copies, path) = (copies.clone(), dir.db());
        Rc::new(move |p, phase| {
            copies.borrow_mut().push((p, phase, TestDir::copy_of(&path)));
            Ok(())
        })
    };
    drop(fault::with(handler, || Database::open_with_options(dir.db(), opts(true)).unwrap()));
    let copies = copies.take();
    assert!(copies.len() > 10);
    for (boundary, (p, phase, copy)) in copies.iter().enumerate() {
        reopen(copy, &format!("killed at {p:?} {phase:?}"));
        let dir = TestDir::new();
        let hits = Cell::new(0);
        let handler: fault::Handler = Rc::new(move |_, _| {
            hits.set(hits.get() + 1);
            if hits.get() - 1 == boundary { Err(disk_error()) } else { Ok(()) }
        });
        drop(fault::with(handler, || Database::open_with_options(dir.db(), opts(true))));
        reopen(&dir, &format!("failed at {p:?} {phase:?}"));
    }
}

#[test]
fn rejected_ddl_leaves_no_trace_in_memory() {
    let dir = template(false);
    let mut db = Database::open_with_options(dir.db(), opts(false)).unwrap();
    db.execute("INSERT INTO log (k, i) VALUES (9, 9);").unwrap();
    let state = |db: &Database| format!("{:?} {:?}", db.catalog, db.hot_buffers.get("log"));
    let before = state(&db);
    for sql in [
        "CREATE TABLE extra (a INTEGER);",
        "CREATE TABLE extra (a INTEGER CHECK (a > 0));",
        "DROP TABLE log;",
        "ALTER TABLE log ADD COLUMN tag INTEGER DEFAULT 7;",
        "ALTER TABLE log ADD COLUMN tag INTEGER DEFAULT 7 CHECK (tag > 0);",
        "ALTER TABLE log DROP COLUMN i;",
        "ALTER TABLE log RENAME COLUMN i TO j;",
        "CREATE INDEX ix_k ON log (k);",
        "DROP INDEX ix_v;",
    ] {
        let res = fault::with(fail_at(Point::WalAppend), || db.execute(sql).map(|_| ()));
        assert!(matches!(res, Err(Error::Io(_))), "{sql}: {res:?}");
        assert_eq!(state(&db), before, "{sql}");
    }
    let res = fault::with(fail_at(Point::WalAppend), || db.set_cluster_by("log", vec!["k".into()]));
    assert!(res.is_err());
    assert_eq!(state(&db), before, "set_cluster_by");
}

#[test]
fn failed_bulk_insert_keeps_earlier_rows_of_a_clustered_table() {
    let dir = TestDir::new();
    let mut db = Database::open_with_options(dir.db(), opts(false)).unwrap();
    db.execute(
        "CREATE TABLE c (id INTEGER PRIMARY KEY, v INTEGER) CLUSTER BY (v);
         CREATE INDEX ix_c ON c (v);
         INSERT INTO c VALUES (1, 900), (2, 901);",
    )
    .unwrap();
    let batch: Vec<Vec<Value>> =
        (10..110).map(|i| vec![Value::Integer(i), Value::Integer(i)]).collect();
    // The third page fails, after two pages reached the file and the index.
    let pages = Cell::new(0);
    let handler: fault::Handler = Rc::new(move |p, phase| {
        if p == Point::PageWrite && phase == Phase::Before {
            pages.set(pages.get() + 1);
            if pages.get() == 3 {
                return Err(disk_error());
            }
        }
        Ok(())
    });
    let res = fault::with(handler, || db.bulk_insert("c", batch.clone()));
    assert!(res.is_err());
    for pass in 0..3 {
        let rows = ints(&mut |q| db.execute(q), "SELECT id FROM c ORDER BY id;").unwrap();
        assert_eq!(rows.iter().map(|r| int(&r[0])).collect::<Vec<_>>(), [1, 2], "pass {pass}");
        assert!(ints(&mut |q| db.execute(q), "SELECT id FROM c WHERE v = 10;").unwrap().is_empty());
        if pass == 0 {
            db.checkpoint().unwrap();
        } else {
            drop(db);
            db = Database::open_with_options(dir.db(), opts(false)).unwrap();
        }
    }
    assert_eq!(db.bulk_insert("c", batch).unwrap(), 100);
    assert_eq!(count(&mut |q| db.execute(q), "c"), 102);
}

#[test]
fn synced_commit_reports_a_wal_directory_entry_that_is_not_durable() {
    let dir = template(true);
    let fail_dir = || fail_at(Point::DirSync);
    let mut db = fault::with(fail_dir(), || Database::open_with_options(dir.db(), opts(true))).unwrap();
    let insert = "INSERT INTO txs VALUES (1);";
    assert!(fault::with(fail_dir(), || db.execute(insert).is_err()));
    assert_eq!(count(&mut |q| db.execute(q), "txs"), 0);
    db.execute(insert).unwrap();
    assert_eq!(count(&mut |q| db.execute(q), "txs"), 1);
}

#[test]
fn failed_commit_reports_whether_its_outcome_is_known() {
    let dir = template(true);
    let mut db = Database::open_with_options(dir.db(), opts(true)).unwrap();
    let insert = "INSERT INTO txs VALUES (1);";
    let e = fault::with(fail_at(Point::WalSync), || db.execute(insert).unwrap_err());
    assert!(!e.is_commit_outcome_unknown(), "{e}");
    let both: fault::Handler = Rc::new(|p, _| match p {
        Point::WalSync | Point::WalRollback => Err(disk_error()),
        _ => Ok(()),
    });
    let e = fault::with(both, || db.execute(insert).unwrap_err());
    assert!(e.is_commit_outcome_unknown(), "{e}");
    assert!(e.to_string().contains("outcome unknown"), "{e}");
}

/// `VACUUM` in one process replaces the MVCC log. The new log can grow past the offset
/// that an idle process remembers.
#[test]
fn idle_mvcc_process_notices_a_log_that_vacuum_replaced() {
    let dir = template(false);
    let a = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
    let b = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
    let mut ca = a.connect();
    let mut cb = b.connect();
    for k in 1..4 {
        ca.execute(&format!("INSERT INTO txs VALUES ({k});")).unwrap();
    }
    assert_eq!(count(&mut |q| cb.execute(q), "txs"), 3);
    let log = with_suffix(&dir.db(), "-mvcc.log");
    let seen = std::fs::metadata(&log).unwrap().len();
    a.vacuum().unwrap();
    let mut k = 10;
    while std::fs::metadata(&log).unwrap().len() <= seen {
        ca.execute(&format!("INSERT INTO txs VALUES ({k});")).unwrap();
        k += 1;
    }
    cb.execute("BEGIN; UPDATE acct SET v = 50 WHERE id = 1;").unwrap();
    ca.execute("UPDATE acct SET v = 60 WHERE id = 1;").unwrap();
    assert!(matches!(cb.commit(), Err(Error::Busy(_))), "missed a write conflict");
    assert_eq!(a.committed_version(), b.committed_version());
    cb.execute("UPDATE acct SET v = 70 WHERE id = 1;").unwrap();
    assert_eq!(a.committed_version(), b.committed_version());
}

/// A process dies between the superblock and the WAL reset. A live process remembers an
/// offset behind the old frames while a third process opens the database and commits.
#[test]
fn live_mvcc_process_keeps_commits_that_follow_old_wal_frames() {
    let dir = template(false);
    let live = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
    let mut c = live.connect();
    c.execute("INSERT INTO txs VALUES (1);").unwrap();
    {
        let dying = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
        fault::with(fail_at(Point::WalTruncate), || dying.checkpoint()).unwrap();
    }
    assert_eq!(count(&mut |q| c.execute(q), "txs"), 1);
    let third = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
    let mut t = third.connect();
    for k in 2..12 {
        t.execute(&format!("INSERT INTO txs VALUES ({k});")).unwrap();
    }
    c.execute("INSERT INTO txs VALUES (12);").unwrap();
    for s in [&live, &third] {
        let mut r = s.connect_readonly();
        assert_eq!(count(&mut |q| r.execute(q), "txs"), 12);
    }
    let copy = TestDir::copy_of(&dir.db());
    let mut db = Database::open_with_options(copy.db(), opts(false)).unwrap();
    assert_eq!(count(&mut |q| db.execute(q), "txs"), 12);
}

/// A process checkpoints and then dies inside its next WAL append, while another process
/// holds an open transaction.
#[test]
fn mvcc_commit_never_lands_behind_a_torn_frame() {
    let dir = template(false);
    let live = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
    let mut c = live.connect();
    c.execute("INSERT INTO txs VALUES (1);").unwrap();
    c.execute("BEGIN; INSERT INTO txs VALUES (2);").unwrap();
    {
        let dying = SharedDatabase::open_with_options(dir.db(), opts(false)).unwrap();
        dying.checkpoint().unwrap();
        let mut wal = std::fs::OpenOptions::new()
            .append(true)
            .open(with_suffix(&dir.db(), "-wal"))
            .unwrap();
        io::Write::write_all(&mut wal, b"SQWL torn frame").unwrap();
    }
    c.commit().unwrap();
    let copy = TestDir::copy_of(&dir.db());
    let mut db = Database::open_with_options(copy.db(), opts(false)).unwrap();
    assert_eq!(count(&mut |q| db.execute(q), "txs"), 2);
}

// ---------------------------------------------------------------------------
// Two processes
// ---------------------------------------------------------------------------

const CHILD_DB: &str = "SQUISHDB_FAULT_CHILD_DB";

/// Not a test on its own. `mvcc_process_dies_at_each_commit_boundary` runs it in a child,
/// which commits one transaction and aborts at the requested boundary.
#[test]
fn mvcc_child_entry() {
    let Ok(db) = std::env::var(CHILD_DB) else { return };
    let kill_at = std::env::var("SQUISHDB_FAULT_CHILD_AT").unwrap();
    let shared = SharedDatabase::open_with_options(&db, opts(true)).unwrap();
    let sql = std::env::var("SQUISHDB_FAULT_CHILD_SQL").unwrap();
    let handler: fault::Handler = Rc::new(move |p, phase| {
        if format!("{p:?} {phase:?}") == kill_at {
            std::process::abort();
        }
        Ok(())
    });
    let _ = fault::with(handler, || shared.connect().execute(&sql));
    panic!("the child did not reach its boundary");
}

#[test]
fn mvcc_process_dies_at_each_commit_boundary() {
    let tpl = template(true);
    let model = initial_model();
    let (tx, committed) = model.next(Op::Tx, 1, true);
    let cases: &[(&str, &str, Option<bool>)] = &[
        ("MvccLogWrite Before", &tx, Some(false)),
        ("MvccLogWrite Half", &tx, Some(false)),
        ("MvccLogWrite After", &tx, Some(false)),
        ("MvccLogSync After", &tx, Some(false)),
        ("WalAppend Before", &tx, Some(false)),
        ("WalAppend Half", &tx, Some(false)),
        ("WalAppend After", &tx, Some(true)),
        ("WalSync Before", &tx, Some(true)),
        ("WalSync After", &tx, Some(true)),
        ("SuperblockWrite Half", "CHECKPOINT;", None),
        ("SuperblockSync After", "CHECKPOINT;", None),
        ("WalTruncate After", "CHECKPOINT;", None),
    ];
    for &(at, sql, persists) in cases {
        let dir = TestDir::copy_of(&tpl.db());
        let shared = SharedDatabase::open_with_options(dir.db(), opts(true)).unwrap();
        let mut rival = shared.connect();
        rival.execute("BEGIN; UPDATE acct SET v = v + 1000 WHERE id = 1;").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "fault_tests::mvcc_child_entry", "--nocapture"])
            .env(CHILD_DB, dir.db())
            .env("SQUISHDB_FAULT_CHILD_AT", at)
            .env("SQUISHDB_FAULT_CHILD_SQL", sql)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && !text.contains("panicked"), "{at}: {text}");

        let mut want = if persists == Some(true) { committed.clone() } else { model.clone() };
        let mut reader = shared.connect_readonly();
        assert_eq!(observe(&mut |q| reader.execute(q)), want, "{at}: after the kill");
        match rival.commit() {
            Ok(()) => {
                assert_ne!(persists, Some(true), "{at}: missed a write conflict");
                want.acct.get_mut(&1).unwrap().0 += 1000;
            }
            Err(Error::Busy(_)) => assert!(persists.is_some(), "{at}: false conflict"),
            Err(e) => panic!("{at}: {e}"),
        }
        // The survivor keeps committing and keeps detecting conflicts.
        let mut late = shared.connect();
        late.execute("BEGIN; UPDATE acct SET v = 0 WHERE id = 1;").unwrap();
        let (sql, next) = want.next(Op::Tx, 7, true);
        shared.connect().execute(&sql).unwrap();
        assert!(matches!(late.commit(), Err(Error::Busy(_))), "{at}: missed a later conflict");
        verify_copy(&TestDir::copy_of(&dir.db()), &[next], true, at);
    }
}
