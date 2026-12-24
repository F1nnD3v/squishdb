//! `squishdb optimize`: plans that change nothing, targets, refused plans, and applied ones.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::optimize::{Layout, OptimizeOptions, OptimizePlan, Target};
use squishdb::pax::CompressionProfile;
use squishdb::types::{Error, Value};
use squishdb::{Database, DbOptions, SharedDatabase};

/// Own temporary directory per test, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("squishdb_optimize_{}_{}", std::process::id(), n));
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

fn open_with(path: &Path, page_rows: usize) -> Database {
    let options = DbOptions { page_rows, auto_checkpoint_rows: usize::MAX, ..DbOptions::default() };
    Database::open_with_options(path, options).unwrap()
}

fn open(path: &Path) -> Database {
    open_with(path, 512)
}

fn noise(i: i64) -> i64 {
    squishdb::index::splitmix64(i as u64) as i64
}

/// Readings of 40 interleaved sensors, each with its own levels.
fn telemetry(db: &mut Database, rows: i64) {
    db.execute(
        "CREATE TABLE t (ts INTEGER, device TEXT, temp INTEGER, hum INTEGER, hpa INTEGER, volts INTEGER);
         CREATE INDEX t_ts ON t (ts);
         CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT) CLUSTER BY (body);
         INSERT INTO notes VALUES (1, 'b'), (2, 'a');",
    )
    .unwrap();
    let row = |i: i64| {
        let d = noise(i).rem_euclid(40);
        let mut row = vec![Value::Integer(1_720_000_000 + 5 * i), Value::Text(format!("sensor-{d:04}"))];
        let level = |c: i64| (noise(d * 4 + c) & 0xFFFF) + (noise(i) >> (2 * c) & 3);
        row.extend((0..4).map(|c| Value::Integer(level(c))));
        row
    };
    db.insert_batch("t", (0..rows).map(row).collect()).unwrap();
    db.checkpoint().unwrap();
}

fn options(target: Target, queries: &[&str]) -> OptimizeOptions {
    OptimizeOptions {
        target,
        table: Some("t".into()),
        queries: queries.iter().map(|q| q.to_string()).collect(),
        sample_pages: 0,
        seed: 0,
    }
}

fn by_device(profile: CompressionProfile) -> Option<Layout> {
    Some(Layout { key: vec!["device".into()], profile })
}

fn rows(db: &mut Database) -> Vec<String> {
    let mut rows = db.scan_all("t").unwrap();
    rows.sort_by_key(|r| r.rowid);
    rows.iter().map(|r| format!("{r:?}")).collect()
}

#[test]
fn size_predicts_and_reaches_fewer_bytes_and_stops_there() {
    let dir = Dir::new();
    let path = dir.file("t.sqdb");
    let mut db = open(&path);
    telemetry(&mut db, 20_000);
    let want = rows(&mut db);
    let file = std::fs::read(&path).unwrap();
    let plan = db.plan_optimize(&options(Target::Size, &[])).unwrap();
    assert!(std::fs::read(&path).unwrap() == file, "planning changed the file");
    let t = &plan.tables[0];
    assert_eq!(t.current_profile, Some(CompressionProfile::Balanced));
    let layout = t.proposed.clone().unwrap_or_else(|| panic!("{}", t.reason));
    assert!(!layout.key.is_empty(), "{layout:?}");
    assert!(t.sampled_rows < t.live_rows && t.predicted_ms.is_empty());

    let report = db.apply_optimize(&plan).unwrap();
    let r = &report.tables[0];
    assert_eq!((r.bytes_before, r.bytes_predicted), (t.stored_bytes, t.predicted_bytes));
    assert!((r.bytes_after as f64) < 0.9 * r.bytes_before as f64, "{report}");
    let error = r.bytes_after as f64 / r.bytes_predicted as f64;
    assert!((0.85..1.15).contains(&error), "{report}");
    drop(db);

    let mut db = open(&path);
    assert_eq!(rows(&mut db), want);
    assert_eq!(db.table_schema("t").unwrap().cluster_by, layout.key);
    assert_eq!(db.table_schema("notes").unwrap().cluster_by, ["body"]);
    // Neither the old plan nor a new one rewrites the table again, whatever the sample says.
    let file = std::fs::read(&path).unwrap();
    assert!(!db.apply_optimize(&plan).unwrap().rewritten);
    for seed in 0..2 {
        let again = db.plan_optimize(&OptimizeOptions { seed, ..options(Target::Size, &[]) }).unwrap();
        assert!(!again.changes_layout(), "{again}");
        assert!(!db.apply_optimize(&again).unwrap().rewritten);
    }
    assert!(std::fs::read(&path).unwrap() == file);
}

#[test]
fn speed_and_balanced_measure_the_given_queries() {
    let dir = Dir::new();
    let mut db = open(&dir.file("t.sqdb"));
    telemetry(&mut db, 10_000);
    let query = "SELECT SUM(temp) FROM t WHERE device = 'sensor-0007'";
    let answer = format!("{:?}", db.execute(query).unwrap());
    let speed = db.plan_optimize(&options(Target::Speed, &[query])).unwrap();
    let t = &speed.tables[0];
    assert!(t.candidates.iter().any(|c| c.layout.key == ["device"]));
    assert!(t.candidates.iter().any(|c| c.layout.profile == CompressionProfile::None));
    assert!(t.candidates.iter().all(|c| c.sample_ms.len() == 1 && c.sample_ms[0] > 0.0));
    assert_eq!((t.current_ms.len(), t.predicted_ms.len(), t.current_sample_ms.len()), (1, 1, 1));

    let balanced = db.plan_optimize(&options(Target::Balanced, &[query, query])).unwrap();
    let t = &balanced.tables[0];
    if let Some(new) = &t.proposed {
        let pick = t.candidates.iter().find(|c| c.layout == *new).unwrap();
        let time = |ms: &[f64]| ms.iter().sum::<f64>();
        assert!(time(&pick.sample_ms) <= 1.1 * time(&t.current_sample_ms));
        assert!(pick.bytes < t.stored_bytes);
    }

    // Timings vary, so the applied layout is fixed here. The report has both kinds of figures.
    let mut plan = speed;
    plan.tables[0].proposed = Some(Layout { key: vec!["DEVICE".into()], profile: CompressionProfile::Fast });
    let report = db.apply_optimize(&plan).unwrap();
    let r = &report.tables[0];
    assert_eq!((r.ms_before.len(), r.ms_predicted.len(), r.ms_after.len()), (1, 1, 1));
    assert_eq!(db.table_schema("t").unwrap().cluster_by, ["device"]);
    assert_eq!(format!("{:?}", db.execute(query).unwrap()), answer);
    assert!(report.to_json().contains("\"ms\":{\"before\":["));

    let mut refused = |options: &OptimizeOptions, message: &str| {
        let error = db.plan_optimize(options).unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
    };
    refused(&options(Target::Speed, &[]), "needs a workload");
    refused(&options(Target::Balanced, &["DELETE FROM t"]), "Not a single SELECT");
    refused(&options(Target::Size, &["SELECT 1 FROM t; SELECT 2 FROM t"]), "Not a single SELECT");
    refused(&options(Target::Balanced, &["SELECT * FROM notes"]), "No such table");
    refused(&OptimizeOptions { table: None, ..options(Target::Size, &[query]) }, "needs a table");
}

#[test]
fn small_empty_and_buffered_tables_have_a_plan() {
    let dir = Dir::new();
    let mut db = open(&dir.file("t.sqdb"));
    db.execute("CREATE TABLE t (a INTEGER, b TEXT); CREATE TABLE empty (a INTEGER);").unwrap();
    let row = |i: i64| vec![Value::Integer(i), Value::Text(format!("text {}", noise(i)))];
    // Only in the WAL, so the table has no stored bytes to compare with.
    db.insert_batch("t", (0..900).map(row).collect()).unwrap();
    let all = OptimizeOptions { table: None, ..options(Target::Size, &[]) };
    let plan = db.plan_optimize(&all).unwrap();
    assert_eq!(plan.tables.len(), 2);
    assert_eq!((plan.tables[0].stored_bytes, plan.tables[0].sampled_rows), (0, 900));
    assert_eq!((plan.tables[1].live_rows, &plan.tables[1].proposed), (0, &None));

    db.checkpoint().unwrap();
    db.execute("DELETE FROM t WHERE a >= 100;").unwrap();
    // A small table is encoded whole, so the prediction is exact.
    let plan = db.plan_optimize(&all).unwrap();
    assert!(plan.changes_layout(), "{plan}");
    let want = rows(&mut db);
    let report = db.apply_optimize(&plan).unwrap();
    let r = &report.tables[0];
    assert!(r.bytes_after.abs_diff(r.bytes_predicted) <= 1, "{report}");
    assert_eq!(rows(&mut db), want);
}

#[test]
fn stale_and_unsupported_plans_and_full_disks_are_refused() {
    let dir = Dir::new();
    let path = dir.file("t.sqdb");
    let mut db = open(&path);
    telemetry(&mut db, 5_000);
    let mut plan = db.plan_optimize(&options(Target::Size, &[])).unwrap();
    plan.tables[0].proposed = by_device(CompressionProfile::Max);
    let json = plan.to_json();
    let mut read_back = OptimizePlan::from_json(&json).unwrap();
    read_back.tables[0].candidates = plan.tables[0].candidates.clone();
    assert_eq!(read_back, plan);

    let file = std::fs::read(&path).unwrap();
    let refuse = |db: &mut Database, change: &dyn Fn(&mut OptimizePlan), message: &str| {
        let mut plan = plan.clone();
        change(&mut plan);
        let error = db.apply_optimize(&plan).unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
        assert!(!dir.file("t.sqdb.vacuum").exists());
        assert!(db.table_schema("t").unwrap().cluster_by.is_empty());
    };
    let key = |p: &mut OptimizePlan, key: &[&str]| {
        p.tables[0].proposed.as_mut().unwrap().key = key.iter().map(|k| k.to_string()).collect();
    };
    refuse(&mut db, &|p| key(p, &["nope"]), "Unknown CLUSTER BY column 'nope'");
    refuse(&mut db, &|p| key(p, &["device", "Device"]), "twice");
    refuse(&mut db, &|p| p.tables.push(p.tables[0].clone()), "twice");
    refuse(&mut db, &|p| p.tables[0].table = "gone".into(), "No such table");
    refuse(&mut db, &|p| p.page_rows = 100, "rows per page");
    refuse(&mut db, &|p| p.generation += 1, "stale");
    refuse(&mut db, &|p| p.catalog_crc32 ^= 1, "stale");
    refuse(&mut db, &|p| p.queries = vec!["DROP TABLE t".into()], "Not a single SELECT");
    if plan.free_bytes.is_some() {
        refuse(&mut db, &|p| p.sort_bytes = u64::MAX, "free bytes");
    }
    db.execute("BEGIN;").unwrap();
    refuse(&mut db, &|_| {}, "transaction");
    db.execute("ROLLBACK;").unwrap();
    assert!(std::fs::read(&path).unwrap() == file, "a refused plan changed the file");
    // A commit makes the plan stale before and after its checkpoint.
    db.execute("INSERT INTO t VALUES (1, 'new', 1, 1, 1, 1);").unwrap();
    refuse(&mut db, &|_| {}, "stale");
    db.checkpoint().unwrap();
    refuse(&mut db, &|_| {}, "stale");
    assert_eq!(db.count_rows("t").unwrap(), 5_001);

    for (from, to, message) in [
        ("\"optimize_version\":1", "\"optimize_version\":2", "version 2"),
        ("\"target\":\"size\"", "\"target\":\"tiny\"", "Unsupported target"),
        ("\"profile\":\"max\"", "\"profile\":\"zstd\"", "unsupported value for 'profile'"),
        ("\"key\":[\"device\"]", "\"key\":[1]", "unsupported value for 'key'"),
        ("\"wal_bytes\":0", "\"wal_bytes\":-1", "unsupported value for 'wal_bytes'"),
        ("\"queries\":[]", "\"query\":[]", "no 'queries'"),
    ] {
        assert!(json.contains(from), "{from} not in {json}");
        let error = OptimizePlan::from_json(&json.replace(from, to)).unwrap_err().to_string();
        assert!(error.contains(message), "{error}");
    }
    assert!(OptimizePlan::from_json(&format!("{json}x")).is_err());
    assert!(OptimizePlan::from_json(&json[..json.len() - 1]).is_err());
}

#[test]
fn readers_and_snapshots_block_a_rewrite() {
    let dir = Dir::new();
    let path = dir.file("t.sqdb");
    let mut db = open_with(&path, DbOptions::default().page_rows);
    telemetry(&mut db, 3_000);
    let mut plan = db.plan_optimize(&options(Target::Size, &[])).unwrap();
    plan.tables[0].proposed = by_device(CompressionProfile::Max);
    drop(db);
    let apply = || squishdb::optimize::apply_to_database(&path, &plan);

    let shared = SharedDatabase::open(&path).unwrap();
    let mut snapshot = shared.connect();
    snapshot.execute("BEGIN; SELECT COUNT(*) FROM t;").unwrap();
    assert!(matches!(apply(), Err(Error::Busy(_))));
    snapshot.execute("COMMIT;").unwrap();
    drop((snapshot, shared));
    let reader = Database::open_readonly(&path).unwrap();
    assert!(matches!(apply(), Err(Error::Busy(_))));
    drop(reader);

    assert!(apply().unwrap().rewritten);
    // Shared connections open the new file, although the MVCC log is older than it.
    let shared = SharedDatabase::open(&path).unwrap();
    let count = shared.connect().execute("SELECT COUNT(*) FROM t WHERE device >= 'sensor-0000';").unwrap();
    assert!(format!("{count:?}").contains("3000"));
    let missing = dir.file("missing.sqdb");
    assert!(matches!(squishdb::optimize::apply_to_database(&missing, &plan), Err(Error::Io(_))));
    assert!(!missing.exists() && !dir.file("missing.sqdb.lock").exists());
}

#[test]
fn the_command_plans_first_and_applies_only_a_plan_file() {
    let dir = Dir::new();
    let path = dir.file("t.sqdb");
    let mut db = open_with(&path, DbOptions::default().page_rows);
    telemetry(&mut db, 20_000);
    drop(db);
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_squishdb")).arg("optimize").arg(&path).args(args).output();
        let out = out.unwrap();
        let text = |b| String::from_utf8(b).unwrap();
        (out.status.success(), text(out.stdout), text(out.stderr))
    };
    let before = std::fs::read(&path).unwrap();
    let plan = dir.file("plan.json");
    let plan = plan.to_str().unwrap();
    let query = "SELECT COUNT(*) FROM t WHERE device = 'sensor-0001'";
    let (ok, text, err) = run(&["--target", "size", "--table", "t", "--query", query, "--out", plan]);
    assert!(ok, "{err}");
    for part in ["t: rewrite.", "max profile", "Nothing was changed.", "--apply", "ms predicted: SELECT"] {
        assert!(text.contains(part), "{part} not in {text}");
    }
    assert!(std::fs::read(&path).unwrap() == before, "a dry run changed the database");
    assert!(!run(&["--target", "size", "--out", plan]).0, "--out replaced a file");

    for (args, message) in [
        (&[][..], "needs --target"),
        (&["--target", "speed"], "needs a workload"),
        (&["--target", "small"], "Unsupported target"),
        (&["--apply", plan, "--target", "size"], "--apply takes no option"),
        (&["--apply"], "Missing value"),
        (&["--target", "size", "--sample", "0"], "Invalid --sample"),
        (&["--target", "size", "--table", "nope"], "No such table"),
    ] {
        let (ok, _, err) = run(args);
        assert!(!ok && err.contains(message), "{args:?}: {err}");
    }

    let (ok, text, err) = run(&["--apply", plan, "--json"]);
    assert!(ok, "{err}");
    assert!(text.contains("\"rewritten\":true"), "{text}");
    let after = std::fs::read(&path).unwrap();
    assert!(after.len() < before.len());
    let (ok, text, _) = run(&["--apply", plan]);
    assert!(ok && text.contains("Nothing to do"), "{text}");
    assert!(std::fs::read(&path).unwrap() == after);
    let (_, json, _) = run(&["--target", "size", "--table", "t", "--json"]);
    assert!(json.contains("\"proposed\":null"), "{json}");
}
