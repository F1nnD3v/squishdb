//! `squishdb analyze --advise`: decisions, held-out estimates against real rewrites, repeatable
//! plans, and an unchanged source.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::advise::{AdviseOptions, ClusterPlan, Decision, LayoutKind, MIN_SAVING};
use squishdb::types::Value;
use squishdb::{Database, DbOptions};

const PAGE_ROWS: usize = 512;

/// Own temporary directory per test, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("squishdb_advise_{}_{}", std::process::id(), n));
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

fn open(path: &Path) -> Database {
    // The tests need rows that stay buffered, so only `checkpoint` writes them out.
    let options = DbOptions {
        page_rows: PAGE_ROWS,
        auto_checkpoint_rows: usize::MAX,
        ..DbOptions::default()
    };
    Database::open_with_options(path, options).unwrap()
}

fn noise(i: i64) -> i64 {
    squishdb::index::splitmix64(i as u64) as i64
}

/// `rows` readings, one every 5 seconds. `device` names the sensor of a row, and every sensor has
/// its own level for each reading.
fn sensors(path: &Path, rows: i64, device: impl Fn(i64) -> i64) -> Database {
    let mut db = open(path);
    db.execute("CREATE TABLE t (ts INTEGER, device TEXT, temp INTEGER, hum INTEGER, hpa INTEGER, volts INTEGER);").unwrap();
    let row = |i: i64| {
        let d = device(i);
        let mut row =
            vec![Value::Integer(1_720_000_000 + 5 * i), Value::Text(format!("sensor-{:04}", d))];
        let level = |c: i64| noise(d * 4 + c) & 0xFFFF;
        row.extend((0..4).map(|c| Value::Integer(level(c) + (noise(i) >> (2 * c) & 3))));
        row
    };
    db.insert_batch("t", (0..rows).map(row).collect()).unwrap();
    db.checkpoint().unwrap();
    db
}

fn advise(db: &mut Database, seed: u64) -> ClusterPlan {
    db.advise_cluster("t", &AdviseOptions { seed, ..AdviseOptions::default() }).unwrap()
}

/// The plan without the time it took.
fn stable_json(plan: &ClusterPlan) -> String {
    ClusterPlan { planning_ms: 0, ..plan.clone() }.to_json()
}

/// Saving of a real rewrite by `key` over a real rewrite without one, each on its own copy.
fn measured_saving(source: &Path, dir: &Dir, key: &[String]) -> f64 {
    let size = |key: &[String]| {
        let copy = dir.file("copy.sqdb");
        std::fs::copy(source, &copy).unwrap();
        let mut db = open(&copy);
        db.set_cluster_by("t", key.to_vec()).unwrap();
        db.vacuum().unwrap();
        drop(db);
        std::fs::metadata(&copy).unwrap().len() as f64
    };
    1.0 - size(key) / size(&[])
}

/// Plans twice with one seed, checks the decision, and compares the prediction with a rewrite.
/// Several columns can identify a sensor, so the check is the real saving and not the key's name.
fn check_against_a_rewrite(build: impl FnOnce(&Path) -> Database, key_helps: bool) {
    let dir = Dir::new();
    let path = dir.file("t.sqdb");
    drop(build(&path));
    let before = std::fs::read(&path).unwrap();
    let mut db = open(&path);
    let plan = advise(&mut db, 0);
    assert_eq!(stable_json(&plan), stable_json(&advise(&mut db, 0)));
    drop(db);
    assert!(std::fs::read(&path).unwrap() == before, "planning changed the file");

    let picked = &plan.layouts[plan.selected.unwrap()];
    assert_eq!(plan.decision == Decision::Recommend, key_helps, "{}", plan.reason);
    assert_eq!(plan.recommended_key, key_helps.then(|| picked.key.clone()));
    let saving = picked.saving.unwrap();
    let real = measured_saving(&path, &dir, &picked.key);
    assert!(
        saving.low - 0.03 <= real && real <= saving.high + 0.03,
        "predicted {:?}, measured {}",
        saving,
        real
    );
    assert_eq!(real >= MIN_SAVING, key_helps, "measured {}", real);
}

#[test]
fn interleaved_sensors_get_a_key() {
    check_against_a_rewrite(|p| sensors(p, 20_000, |i| noise(i).rem_euclid(40)), true);
}

#[test]
fn sorted_data_keeps_its_order() {
    check_against_a_rewrite(|p| sensors(p, 20_000, |i| i / 500), false);
}

#[test]
fn random_identifiers_keep_their_order() {
    let build = |p: &Path| {
        let mut db = open(p);
        db.execute("CREATE TABLE t (token TEXT, owner INTEGER);").unwrap();
        let row = |i| vec![Value::Text(format!("{:016x}", noise(i))), Value::Integer(noise(!i))];
        db.insert_batch("t", (0..20_000).map(row).collect()).unwrap();
        db.checkpoint().unwrap();
        db
    };
    check_against_a_rewrite(build, false);
}

#[test]
fn skewed_sensors_get_a_key() {
    // Sensor 0 sends half of the rows, sensor 1 a quarter, and so on.
    let device = |i| noise(i).trailing_zeros().min(12) as i64;
    check_against_a_rewrite(|p| sensors(p, 20_000, device), true);
}

#[test]
fn a_changing_distribution_gets_a_key() {
    // One sensor at first, 40 interleaved ones later.
    let device = |i| if i < 8_000 { 0 } else { noise(i).rem_euclid(40) };
    check_against_a_rewrite(|p| sensors(p, 20_000, device), true);
}

#[test]
fn a_key_that_makes_the_table_larger_is_reported() {
    let dir = Dir::new();
    let mut db = open(&dir.file("t.sqdb"));
    db.execute("CREATE TABLE t (ts INTEGER, mixed INTEGER) CLUSTER BY (mixed);").unwrap();
    let row = |i| vec![Value::Integer(1_720_000_000 + 5 * i), Value::Integer(noise(i) & 63)];
    db.insert_batch("t", (0..20_000).map(row).collect()).unwrap();
    db.vacuum().unwrap();
    let plan = advise(&mut db, 0);
    assert_eq!(plan.current_key, ["mixed"]);
    assert_eq!(plan.recommended_key, Some(vec!["ts".to_string()]), "{}", plan.reason);
    assert_eq!(plan.layouts[0].kind, LayoutKind::CurrentOrder);
    assert_eq!(plan.layouts[1].key, ["mixed"]);
}

#[test]
fn a_ticks_plan_measures_time_symbol_and_time_and_the_current_order() {
    let dir = Dir::new();
    let mut db = open(&dir.file("t.sqdb"));
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, symbol TEXT, ts INTEGER, price REAL);").unwrap();
    let row = |i: i64| {
        let symbol = i * 7 % 30;
        vec![
            Value::Integer(i),
            Value::Text(format!("SYM{}", symbol)),
            Value::Integer(1_700_000_000_000 + 250 * i),
            Value::Real((symbol * 100 + (noise(i) & 7)) as f64 / 4.0),
        ]
    };
    db.insert_batch("t", (0..20_000).map(row).collect()).unwrap();
    db.checkpoint().unwrap();
    let predicates = vec!["symbol = 'SYM3'".to_string(), "ts < 1700002500000".to_string()];
    let options = AdviseOptions { predicates, ..AdviseOptions::default() };
    let plan = db.advise_cluster("T", &options).unwrap();
    let find = |kind, key: &[&str]| {
        plan.layouts.iter().find(|l| l.kind == kind && l.key == key).unwrap_or_else(|| panic!("{:?}", key))
    };
    let current = find(LayoutKind::CurrentOrder, &[]);
    let by_time = find(LayoutKind::Rewrite, &["ts"]);
    let by_symbol = find(LayoutKind::Rewrite, &["symbol", "ts"]);
    assert!(plan.recommended_key.is_some(), "{}", plan.reason);
    assert!(by_symbol.total_bytes() < by_time.total_bytes());
    assert!(by_symbol.rowid_bytes > 0 && by_symbol.catalog_bytes > 0);

    // A predicate can prefer another order than the bytes do, so the plan shows both.
    assert!(by_symbol.reads[0].rows_fraction < 0.2 && current.reads[0].rows_fraction == 1.0);
    assert!(by_symbol.reads[1].rows_fraction > current.reads[1].rows_fraction);
    assert_eq!(current.reads[1].predicate, "ts < 1700002500000");

    // With that key in place there is nothing left to recommend.
    db.set_cluster_by("t", vec!["symbol".into(), "ts".into()]).unwrap();
    db.vacuum().unwrap();
    let plan = advise(&mut db, 0);
    assert_eq!(plan.decision, Decision::CurrentKeyIsBest, "{}", plan.reason);
    assert_eq!((plan.current_key.len(), plan.recommended_key), (2, None));

    let error = |text: &str| {
        let options = AdviseOptions { predicates: vec![text.into()], ..AdviseOptions::default() };
        open(&dir.file("other.sqdb")).advise_cluster("t", &options).unwrap_err().to_string()
    };
    assert!(error("x = 1").contains("No such table"));
    let options = AdviseOptions { predicates: vec!["nope = 1".into()], ..AdviseOptions::default() };
    assert!(db.advise_cluster("t", &options).unwrap_err().to_string().contains("nope"));
}

#[test]
fn weak_evidence_gives_no_recommendation() {
    let dir = Dir::new();
    let mut db = sensors(&dir.file("small.sqdb"), 4 * PAGE_ROWS as i64 - 1, |i| i * 7 % 40);
    let plan = advise(&mut db, 0);
    assert_eq!(plan.decision, Decision::NotEnoughRows);
    assert!(plan.layouts.is_empty() && plan.sample.is_empty() && plan.recommended_key.is_none());
    assert!(plan.to_json().contains("\"recommended_key\":null,\"baseline\":null"));
    // One more row fills a page for each set.
    db.execute("INSERT INTO t VALUES (1, 'sensor-0001', 1, 1, 1, 1);").unwrap();
    assert_ne!(advise(&mut db, 0).decision, Decision::NotEnoughRows);

    db.execute("CREATE TABLE same (id INTEGER PRIMARY KEY, a TEXT, b INTEGER);").unwrap();
    let row = |i| vec![Value::Integer(i), Value::Text("x".into()), Value::Null];
    db.insert_batch("same", (0..4_000).map(row).collect()).unwrap();
    let plan = db.advise_cluster("same", &AdviseOptions::default()).unwrap();
    assert_eq!((plan.decision, plan.selected), (Decision::NoCandidate, None));
}

#[test]
fn the_sample_covers_buffered_rows_and_skips_deleted_ones() {
    let dir = Dir::new();
    let mut db = sensors(&dir.file("t.sqdb"), 6_000, |i| i * 7 % 40);
    db.execute("DELETE FROM t WHERE ts < 1720005000;").unwrap();
    let row = |i: i64| {
        let mut row = vec![Value::Integer(1_720_100_000 + i), Value::Text("late".into())];
        row.extend([i, 0, 0, 0].map(Value::Integer));
        row
    };
    // Less than a page, so the rows stay in memory and the WAL.
    db.insert_batch("t", (0..500).map(row).collect()).unwrap();
    db.execute("CREATE INDEX t_device ON t (device);").unwrap();
    db.insert_batch("t", (500..900).map(row).collect()).unwrap();
    let plan = advise(&mut db, 3);
    assert_eq!(plan.live_rows, 5_900);
    assert!(plan.buffered_rows > 0);
    let last = plan.sample.last().unwrap();
    assert!(last.first_row + last.rows > plan.live_rows - plan.buffered_rows, "{:?}", last);
    assert!(plan.layouts.iter().all(|l| l.index_bytes > 0));
    assert!(plan.vacuum_temp_bytes.unwrap() > 0);
}

#[test]
fn the_command_prints_the_plan_and_leaves_the_files_alone() {
    let dir = Dir::new();
    let source = dir.file("source.sqdb");
    let mut db = open(&source);
    db.execute("CREATE TABLE \"my \"\"t\" (device INTEGER, temp INTEGER); CREATE TABLE tiny (a TEXT);").unwrap();
    let row = |i: i64| vec![Value::Integer(i * 7 % 40), Value::Integer(i * 7 % 40 * 1000 + (noise(i) & 3))];
    db.insert_batch("my \"t", (0..70_000).map(row).collect()).unwrap();
    db.checkpoint().unwrap();
    db.execute("INSERT INTO tiny VALUES ('only in the WAL');").unwrap();
    // Closing the database would empty the WAL, so copy both files first.
    let path = dir.file("t.sqdb");
    std::fs::copy(&source, &path).unwrap();
    std::fs::copy(dir.file("source.sqdb-wal"), dir.file("t.sqdb-wal")).unwrap();
    let files = || (std::fs::read(&path).unwrap(), std::fs::read(dir.file("t.sqdb-wal")).unwrap());
    let before = files();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_squishdb")).arg("analyze").arg(&path).args(args).output();
        let out = out.unwrap();
        (out.status.success(), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    };
    let (ok, text, err) = run(&["--advise"]);
    assert!(ok, "{}", err);
    assert!(text.contains("To apply it: ALTER TABLE \"my \"\"t\" CLUSTER BY (\"device\"); VACUUM;"), "{}", text);
    assert!(text.contains("VACUUM writes a second file of about"), "{}", text);
    assert!(text.contains("CLUSTER BY advice for tiny: no recommendation"), "{}", text);
    let (ok, json, _) = run(&["--advise", "--json", "--seed", "9", "--table", "my \"t", "--where", "device = 3"]);
    assert!(ok);
    let generation = Database::open_readonly(&path).unwrap().stats().unwrap().generation;
    for part in [
        format!("\"cluster_plan\":{{\"plan_version\":1,\"source\":{{\"generation\":{},", generation),
        "\"decision\":\"recommend\"".into(),
        "\"recommended_key\":[\"device\"]".into(),
        "\"seed\":9".into(),
        "\"predicate\":\"device = 3\"".into(),
    ] {
        assert!(json.contains(&part), "{} not in {}", part, json);
    }
    assert!(run(&["--json"]).1.contains("\"cluster_plan\":null"));
    let (_, text, _) = run(&["--advise", "--table", "my \"t", "--where", "'a' = 'b\n'"]);
    assert!(text.contains("Rows read for 'a' = 'b\\n':"), "{}", text);
    for (args, message) in [
        (&["--seed", "1"][..], "need --advise"),
        (&["--advise", "--where", "device = 3"], "--where needs --table"),
        (&["--advise", "--seed", "x"], "Invalid --seed value"),
        (&["--advise", "--table", "tiny", "--where", "nope = 3"], "nope"),
    ] {
        let (ok, _, err) = run(args);
        assert!(!ok && err.contains(message), "{:?}: {}", args, err);
    }
    assert!(files() == before, "the command changed the database or its WAL");

    // A damaged page is a finding, and the storage report still comes out.
    let mut bytes = before.0.clone();
    bytes[1024 + 200] ^= 0xFF;
    std::fs::write(&path, bytes).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_squishdb"))
        .args(["analyze", path.to_str().unwrap(), "--advise", "--json"])
        .output()
        .unwrap();
    let json = String::from_utf8(out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", json);
    assert!(json.contains("\"cluster_plan\":null"), "{}", json);
    assert!(json.contains("\"object\":\"table 'my \\\"t' advice\""), "{}", json);
}
