//! Random corruption of the .sqdb file and its WAL.
//!
//! Every page, catalog block and WAL frame carries a CRC32, so a damaged file
//! must either fail to open, fail the query with an error, or return exactly
//! the committed data. A panic or silently wrong rows is a bug.
//!
//! Longer runs:
//!   SQUISHDB_CORRUPT_CASES=20000 cargo test --release --test file_corruption -- --nocapture

use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

static PANIC_MSG: Mutex<Option<String>> = Mutex::new(None);

fn install_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        panic::set_hook(Box::new(|info| {
            let msg = info
                .payload()
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| info.payload().downcast_ref::<String>().cloned())
                .unwrap_or_default();
            let loc = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            *PANIC_MSG.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!("{} at {}", msg, loc));
        }));
    });
}

fn dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("squishdb_corrupt_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn sidecar(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn opts() -> DbOptions {
    let mut o = DbOptions::default();
    o.page_rows = 32;
    o.auto_checkpoint_rows = 1_000_000;
    o.parallel_workers = 1;
    o
}

fn render_all(db: &mut Database) -> squishdb::types::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut names = db.table_names();
    names.sort();
    for t in names {
        for r in db.execute(&format!("SELECT * FROM {} ORDER BY id", t))? {
            if let QueryResult::Rows { rows, .. } = r {
                for row in rows {
                    let cells: Vec<String> = row
                        .iter()
                        .map(|v| match v {
                            Value::Real(f) => format!("R{:x}", f.to_bits()),
                            o => format!("{:?}", o),
                        })
                        .collect();
                    out.push(format!("{}:{}", t, cells.join("|")));
                }
            }
        }
        // Indexed lookups read separate blocks; exercise them too.
        let _ = db.execute(&format!("SELECT COUNT(*) FROM {} WHERE k = 'k7'", t))?;
    }
    Ok(out)
}

/// Builds a database with checkpointed pages, indexes, a deleted range and
/// rows that live only in the WAL. Returns (db bytes, wal bytes, expected
/// rows with WAL, expected rows without WAL).
fn build(path: &Path) -> (Vec<u8>, Vec<u8>, Vec<String>, Vec<String>) {
    let mut db = Database::open_with_options(path, opts()).unwrap();
    db.execute("CREATE TABLE a (id INTEGER PRIMARY KEY, k TEXT, v REAL, n INTEGER, b BLOB) CLUSTER BY (k);")
        .unwrap();
    db.execute("CREATE TABLE z (id INTEGER PRIMARY KEY, k TEXT UNIQUE, n INTEGER);").unwrap();
    db.execute("CREATE INDEX ia ON a (n); CREATE INDEX ik ON a USING HASH (k);").unwrap();
    for i in 0..300i64 {
        db.execute(&format!(
            "INSERT INTO a VALUES ({}, 'k{}', {}, {}, X'{:02x}{:02x}');",
            i,
            i % 23,
            i as f64 * 0.25,
            i * i - 4000,
            i % 256,
            (i * 7) % 256
        ))
        .unwrap();
        db.execute(&format!("INSERT INTO z VALUES ({}, 'k{}', {});", i, i, -i)).unwrap();
    }
    db.checkpoint().unwrap();
    db.execute("DELETE FROM a WHERE id BETWEEN 40 AND 90; UPDATE z SET n = 1 WHERE id < 10;").unwrap();
    db.checkpoint().unwrap();
    let no_wal = render_all(&mut db).unwrap();
    for i in 300..340i64 {
        db.execute(&format!("INSERT INTO a VALUES ({}, 'k{}', 1.5, {}, NULL);", i, i % 5, i)).unwrap();
    }
    db.execute("UPDATE a SET v = -1.0 WHERE id = 5;").unwrap();
    let with_wal = render_all(&mut db).unwrap();
    // Simulate a crash so the WAL stays on disk.
    std::mem::forget(db);
    let db_bytes = std::fs::read(path).unwrap();
    let wal_bytes = std::fs::read(sidecar(path, "-wal")).unwrap_or_default();
    (db_bytes, wal_bytes, with_wal, no_wal)
}

fn corrupt(rng: &mut Rng, bytes: &mut Vec<u8>) -> String {
    if bytes.is_empty() {
        return "empty".into();
    }
    let pos = rng.below(bytes.len());
    match rng.below(6) {
        0 => {
            let bit = rng.below(8);
            bytes[pos] ^= 1 << bit;
            format!("flip bit {} at {}", bit, pos)
        }
        1 => {
            let len = 1 + rng.below(64);
            let end = (pos + len).min(bytes.len());
            for b in &mut bytes[pos..end] {
                *b = 0;
            }
            format!("zero {}..{}", pos, end)
        }
        2 => {
            bytes.truncate(pos);
            format!("truncate to {}", pos)
        }
        3 => {
            let v = rng.below(256) as u8;
            bytes[pos] = v;
            format!("set byte {} to {:#x}", pos, v)
        }
        4 => {
            let len = 1 + rng.below(16);
            let end = (pos + len).min(bytes.len());
            for b in &mut bytes[pos..end] {
                *b = 0xFF;
            }
            format!("0xFF {}..{}", pos, end)
        }
        _ => {
            let extra = 1 + rng.below(4096);
            for _ in 0..extra {
                bytes.push(rng.below(256) as u8);
            }
            format!("append {} random bytes", extra)
        }
    }
}

/// Opens and reads a corrupted copy. Returns Err(description) on a bug.
/// `verified_states` are the row sets allowed when the integrity check verifies the copy.
fn check(path: &Path, expected: &[Vec<String>], verified_states: &[Vec<String>]) -> Result<&'static str, String> {
    *PANIC_MSG.lock().unwrap() = None;
    let r = panic::catch_unwind(AssertUnwindSafe(|| -> Result<&'static str, String> {
        // The integrity check must not panic, change the files, or verify a file that reads wrong.
        let read_files = || [path.to_path_buf(), sidecar(path, "-wal")].map(|f| std::fs::read(f).unwrap());
        let before = read_files();
        let verified = squishdb::check_database(path, true)
            .map_or(false, |r| r.outcome() == squishdb::CheckOutcome::Verified);
        if read_files() != before {
            return Err("the integrity check changed a file".into());
        }
        let mut db = match Database::open_with_options(path, opts()) {
            Ok(d) => d,
            Err(e) if verified => return Err(format!("verified file does not open: {}", e)),
            Err(_) => return Ok("open error"),
        };
        match render_all(&mut db) {
            Err(e) if verified => Err(format!("verified file does not read: {}", e)),
            Err(_) => Ok("read error"),
            Ok(rows) => {
                if verified && !verified_states.contains(&rows) {
                    return Err("verified file lost committed rows".into());
                }
                if expected.iter().any(|e| *e == rows) {
                    Ok("intact")
                } else {
                    Err(format!("silent corruption: query returned {} rows that match no committed state", rows.len()))
                }
            }
        }
    }));
    match r {
        Ok(v) => v,
        Err(_) => Err(format!("panic: {}", PANIC_MSG.lock().unwrap().take().unwrap_or_default())),
    }
}

fn run(target_wal: bool) {
    install_hook();
    let d = dir(if target_wal { "wal" } else { "db" });
    let base = d.join("base.sqdb");
    let (db_bytes, wal_bytes, with_wal, no_wal) = build(&base);
    let cases: usize = std::env::var("SQUISHDB_CORRUPT_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(400);
    let seed: u64 = std::env::var("SQUISHDB_CORRUPT_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(99);
    let mut rng = Rng(seed + target_wal as u64);
    let mut findings: Vec<String> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut tally = std::collections::BTreeMap::new();
    let work = d.join("work.sqdb");

    // When the WAL is damaged, recovery may stop at the damaged frame, so any
    // prefix of the WAL transactions is a valid state. Rows are compared per
    // table, so prefixes show up as the full state or the checkpointed state
    // plus some WAL rows. Collect each prefix state by replaying a truncated WAL.
    let mut allowed = vec![with_wal.clone(), no_wal.clone()];
    if target_wal {
        let mut cut = 0;
        while cut < wal_bytes.len() {
            cut += 1 + wal_bytes.len() / 200;
            let p = d.join("prefix.sqdb");
            std::fs::write(&p, &db_bytes).unwrap();
            std::fs::write(sidecar(&p, "-wal"), &wal_bytes[..cut.min(wal_bytes.len())]).unwrap();
            let _ = std::fs::remove_file(sidecar(&p, ".lock"));
            if let Ok(mut db) = Database::open_with_options(&p, opts()) {
                if let Ok(rows) = render_all(&mut db) {
                    if !allowed.contains(&rows) {
                        allowed.push(rows);
                    }
                }
            }
        }
    }

    for i in 0..cases {
        let mut db_copy = db_bytes.clone();
        let mut wal_copy = wal_bytes.clone();
        let n = 1 + rng.below(3);
        let mut what = Vec::new();
        for _ in 0..n {
            if target_wal {
                what.push(format!("wal: {}", corrupt(&mut rng, &mut wal_copy)));
            } else {
                what.push(format!("db: {}", corrupt(&mut rng, &mut db_copy)));
            }
        }
        std::fs::write(&work, &db_copy).unwrap();
        std::fs::write(sidecar(&work, "-wal"), &wal_copy).unwrap();
        let _ = std::fs::remove_file(sidecar(&work, ".lock"));
        // Damage to the main file never hides rows from a verified copy. A cut WAL may end early.
        let verified_states = if target_wal { &allowed[..] } else { &allowed[..1] };
        match check(&work, &allowed, verified_states) {
            Ok(kind) => *tally.entry(kind).or_insert(0usize) += 1,
            Err(msg) => {
                let key: String = msg.split(" at ").last().unwrap_or(&msg).to_string();
                let key = if msg.starts_with("silent") { "silent".to_string() } else { key };
                if seen.insert(key) {
                    let repro = d.join(format!("finding{}.sqdb", i));
                    std::fs::copy(&work, &repro).unwrap();
                    std::fs::copy(sidecar(&work, "-wal"), sidecar(&repro, "-wal")).unwrap();
                    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("fuzz-findings");
                    let _ = std::fs::create_dir_all(&out);
                    let _ = std::fs::copy(&repro, out.join(format!("corrupt-{}-{}.sqdb", if target_wal { "wal" } else { "db" }, i)));
                    let _ = std::fs::copy(sidecar(&repro, "-wal"), out.join(format!("corrupt-{}-{}.sqdb-wal", if target_wal { "wal" } else { "db" }, i)));
                    findings.push(format!("case {} ({}): {}", i, what.join(", "), msg));
                }
            }
        }
    }
    eprintln!("{} cases, outcomes {:?}, file {} bytes, wal {} bytes", cases, tally, db_bytes.len(), wal_bytes.len());
    let _ = std::fs::remove_dir_all(&d);
    assert!(findings.is_empty(), "{} distinct findings:\n{}", findings.len(), findings.join("\n"));
}

#[test]
fn corrupted_main_file_never_panics_or_returns_wrong_rows() {
    run(false);
}

#[test]
fn corrupted_wal_never_panics_or_returns_wrong_rows() {
    run(true);
}
