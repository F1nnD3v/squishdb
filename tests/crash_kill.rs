//! Process-kill crash tests.
//!
//! The test binary re-runs itself as a child process that writes to a database
//! and logs every transaction after `execute` returns Ok. The parent sends
//! SIGKILL (or TerminateProcess on Windows) at a random moment, reopens the
//! database, and checks that every acknowledged transaction is present, that
//! no transaction is half applied, and that the data matches a model.
//!
//! A killed process keeps its completed write() calls in the OS page cache, so
//! these tests cover process crashes. They do not simulate power loss.
//!
//! Longer runs:
//!   SQUISHDB_CRASH_ROUNDS=500 cargo test --release --test crash_kill -- --nocapture

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult, SharedDatabase};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn payload(k: i64) -> String {
    // Mix short and long values so pages use several codecs.
    let len = if k % 17 == 0 { 2000 } else { (k % 40) as usize };
    let mut s = format!("p{}_", k);
    while s.len() < len {
        s.push((b'a' + (k as u8 % 26)) as char);
    }
    s
}

fn opts(sync: bool) -> DbOptions {
    let mut o = DbOptions::default();
    o.page_rows = 64;
    o.auto_checkpoint_rows = 150;
    o.sync_wal = sync;
    o.parallel_workers = 2;
    o
}

/// What transaction k does. Returns the SQL for the whole transaction.
fn tx_sql(w: i64, k: i64) -> String {
    let t = format!("t{}", w);
    if k % 5 == 0 {
        format!(
            "BEGIN; INSERT INTO {t} VALUES ({k}, '{p}', {v}); UPDATE {t} SET v = v + 1 WHERE id = {a}; \
             DELETE FROM {t} WHERE id = {d}; UPDATE meta SET last = {k} WHERE id = {w}; COMMIT;",
            t = t,
            k = k,
            p = payload(k),
            v = k * 3,
            a = k - 1,
            d = k - 3,
            w = w
        )
    } else {
        format!(
            "BEGIN; INSERT INTO {t} VALUES ({k}, '{p}', {v}); UPDATE meta SET last = {k} WHERE id = {w}; COMMIT;",
            t = t,
            k = k,
            p = payload(k),
            v = k * 3,
            w = w
        )
    }
}

/// Expected contents of table t{w} after transactions 1..=n.
fn model(n: i64) -> BTreeMap<i64, (String, i64)> {
    let mut m = BTreeMap::new();
    for k in 1..=n {
        m.insert(k, (payload(k), k * 3));
        if k % 5 == 0 {
            if let Some(r) = m.get_mut(&(k - 1)) {
                r.1 += 1;
            }
            m.remove(&(k - 3));
        }
    }
    m
}

fn temp_dir(tag: &str) -> PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("squishdb_crashkill_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn rows_of(res: Vec<QueryResult>) -> Vec<Vec<Value>> {
    for r in res {
        if let QueryResult::Rows { rows, .. } = r {
            return rows;
        }
    }
    Vec::new()
}

enum Conn {
    Single(Database),
    Mvcc(squishdb::MvccConnection, SharedDatabase),
}

impl Conn {
    fn execute(&mut self, sql: &str) -> squishdb::types::Result<Vec<QueryResult>> {
        match self {
            Conn::Single(d) => d.execute(sql),
            Conn::Mvcc(c, _) => c.execute(sql),
        }
    }
    fn maintenance(&mut self, k: i64) -> squishdb::types::Result<()> {
        match self {
            Conn::Single(d) => {
                if k % 37 == 0 {
                    d.checkpoint()?;
                }
                if k % 101 == 0 {
                    d.vacuum()?;
                }
                if k % 53 == 0 {
                    if d.index_names().iter().any(|i| i == "ix_v") {
                        d.execute("DROP INDEX ix_v;")?;
                    } else {
                        d.execute("CREATE INDEX ix_v ON t0 (v);")?;
                    }
                }
                Ok(())
            }
            Conn::Mvcc(_, s) => {
                if k % 37 == 0 {
                    s.checkpoint()?;
                }
                Ok(())
            }
        }
    }
}

fn read_last(conn: &mut Conn, w: i64) -> i64 {
    let rows = rows_of(conn.execute(&format!("SELECT last FROM meta WHERE id = {};", w)).unwrap());
    match rows.first().and_then(|r| r.first()) {
        Some(Value::Integer(n)) => *n,
        other => panic!("meta row {} missing: {:?}", w, other),
    }
}

/// Child entry point: run transactions until killed.
fn child_main(db_path: &Path, ack_path: &Path, w: i64, mvcc: bool, sync: bool) {
    let mut conn = if mvcc {
        let mut shared = None;
        // Another writer may hold the lock for a moment during its own open.
        for _ in 0..200 {
            match SharedDatabase::open_with_options(db_path, opts(sync)) {
                Ok(s) => {
                    shared = Some(s);
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
        let s = shared.expect("open shared db");
        Conn::Mvcc(s.connect(), s)
    } else {
        Conn::Single(Database::open_with_options(db_path, opts(sync)).unwrap())
    };
    let mut ack = std::fs::OpenOptions::new().create(true).append(true).open(ack_path).unwrap();
    let mut k = read_last(&mut conn, w) + 1;
    // A kill can land between COMMIT and the ack write, so the last commit of
    // a round may be missing from the ack file. This process just reopened
    // the database and saw k - 1, so record it as acknowledged. Otherwise two
    // such rounds in a row leave the ack file two transactions behind.
    // The leading newline ends any line a kill left half written.
    ack.write_all(format!("\n{}\n", k - 1).as_bytes()).unwrap();
    loop {
        let sql = tx_sql(w, k);
        loop {
            match conn.execute(&sql) {
                Ok(_) => break,
                Err(e) => {
                    // MVCC writers may hit a conflict on meta; retry the same transaction.
                    let _ = conn.execute("ROLLBACK;");
                    if !mvcc {
                        panic!("tx {} failed: {}", k, e);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        }
        // One write per line: writeln! can split the number and the newline
        // into two writes, and a kill between them leaves a torn line.
        ack.write_all(format!("{}\n", k).as_bytes()).unwrap();
        conn.maintenance(k).unwrap();
        k += 1;
    }
}

fn last_ack(ack_path: &Path) -> i64 {
    let text = std::fs::read_to_string(ack_path).unwrap_or_default();
    // Only count lines that end in a newline. A kill can cut the last one short.
    let complete = match text.rfind('\n') {
        Some(i) => &text[..i],
        None => "",
    };
    complete
        .lines()
        .filter_map(|l| l.trim().parse::<i64>().ok())
        .last()
        .unwrap_or(0)
}

fn verify(db_path: &Path, writers: i64, acks: &[i64], round: usize) -> Vec<i64> {
    let mut db = Database::open_with_options(db_path, opts(false))
        .unwrap_or_else(|e| panic!("round {}: database failed to open after kill: {}", round, e));
    let mut lasts = Vec::new();
    for w in 0..writers {
        let rows = rows_of(db.execute(&format!("SELECT last FROM meta WHERE id = {};", w)).unwrap());
        let n = match rows.first().and_then(|r| r.first()) {
            Some(Value::Integer(n)) => *n,
            other => panic!("round {}: meta row {} missing: {:?}", round, w, other),
        };
        let a = acks[w as usize];
        assert!(
            n == a || n == a + 1,
            "round {}: writer {} acknowledged tx {} but database holds tx {}",
            round,
            w,
            a,
            n
        );
        let got = rows_of(db.execute(&format!("SELECT id, p, v FROM t{} ORDER BY id;", w)).unwrap());
        let want = model(n);
        let got_map: BTreeMap<i64, (String, i64)> = got
            .iter()
            .map(|r| match (&r[0], &r[1], &r[2]) {
                (Value::Integer(id), Value::Text(p), Value::Integer(v)) => (*id, (p.clone(), *v)),
                other => panic!("round {}: bad row {:?}", round, other),
            })
            .collect();
        if got_map != want {
            let missing: Vec<_> = want.keys().filter(|k| !got_map.contains_key(k)).take(5).collect();
            let extra: Vec<_> = got_map.keys().filter(|k| !want.contains_key(k)).take(5).collect();
            let changed: Vec<_> = want.iter().filter(|(k, v)| got_map.get(k).map_or(false, |g| g != *v)).map(|(k, _)| k).take(5).collect();
            panic!(
                "round {}: writer {} table t{} does not match tx {}: {} rows vs {} expected, missing {:?}, extra {:?}, changed {:?}",
                round, w, w, n, got_map.len(), want.len(), missing, extra, changed
            );
        }
        // Index and full scan must agree after recovery.
        if let Some(target) = want.keys().nth(want.len() / 2) {
            let v = want[target].1;
            let a = rows_of(db.execute(&format!("SELECT id FROM t{} WHERE v = {};", w, v)).unwrap());
            let b = rows_of(db.execute(&format!("SELECT id FROM t{} WHERE (v = {}) OR (0 = 1);", w, v)).unwrap());
            assert_eq!(a.len(), b.len(), "round {}: index lookup disagrees with full scan after recovery", round);
        }
        lasts.push(n);
    }
    lasts
}

fn create_tables(db_path: &Path, writers: i64, sync: bool) {
    let mut db = Database::open_with_options(db_path, opts(sync)).unwrap();
    db.execute("CREATE TABLE meta (id INTEGER PRIMARY KEY, last INTEGER);").unwrap();
    for w in 0..writers {
        db.execute(&format!("CREATE TABLE t{} (id INTEGER PRIMARY KEY, p TEXT, v INTEGER);", w)).unwrap();
        db.execute(&format!("INSERT INTO meta VALUES ({}, 0);", w)).unwrap();
    }
}

fn run_kill_rounds(tag: &str, writers: i64, mvcc: bool, sync: bool) {
    let dir = temp_dir(tag);
    let db_path = dir.join("crash.sqdb");
    create_tables(&db_path, writers, sync);
    let rounds: usize = std::env::var("SQUISHDB_CRASH_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(12);
    let seed: u64 = std::env::var("SQUISHDB_CRASH_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0xC0FFEE);
    let mut rng = Rng(seed ^ tag.len() as u64);
    let exe = std::env::current_exe().unwrap();
    let mut total = vec![0i64; writers as usize];
    for round in 0..rounds {
        let mut children = Vec::new();
        for w in 0..writers {
            let ack = dir.join(format!("ack{}.log", w));
            let child = Command::new(&exe)
                .args(["--exact", "crash_child_entry", "--nocapture", "--test-threads=1"])
                .env("SQUISHDB_CRASH_CHILD", &db_path)
                .env("SQUISHDB_CRASH_ACK", &ack)
                .env("SQUISHDB_CRASH_WRITER", w.to_string())
                .env("SQUISHDB_CRASH_MVCC", if mvcc { "1" } else { "0" })
                .env("SQUISHDB_CRASH_SYNC", if sync { "1" } else { "0" })
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            children.push(child);
        }
        let delay = 20 + rng.below(400);
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(delay) {
            for c in children.iter_mut() {
                if let Ok(Some(status)) = c.try_wait() {
                    let mut err = String::new();
                    if let Some(mut e) = c.stderr.take() {
                        use std::io::Read;
                        let _ = e.read_to_string(&mut err);
                    }
                    panic!("round {}: writer exited on its own with {:?}:\n{}", round, status, err);
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        for c in children.iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let acks: Vec<i64> = (0..writers).map(|w| last_ack(&dir.join(format!("ack{}.log", w)))).collect();
        let lasts = verify(&db_path, writers, &acks, round);
        for (i, n) in lasts.iter().enumerate() {
            assert!(*n >= total[i], "round {}: writer {} went back from tx {} to {}", round, i, total[i], n);
            total[i] = *n;
        }
    }
    eprintln!("{}: {} rounds, transactions per writer {:?}", tag, rounds, total);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Not a real test: the parent runs this in a child process.
#[test]
fn crash_child_entry() {
    let Ok(db) = std::env::var("SQUISHDB_CRASH_CHILD") else { return };
    let ack = std::env::var("SQUISHDB_CRASH_ACK").unwrap();
    let w: i64 = std::env::var("SQUISHDB_CRASH_WRITER").unwrap().parse().unwrap();
    let mvcc = std::env::var("SQUISHDB_CRASH_MVCC").unwrap() == "1";
    let sync = std::env::var("SQUISHDB_CRASH_SYNC").unwrap() == "1";
    child_main(Path::new(&db), Path::new(&ack), w, mvcc, sync);
}

fn storage_fault_paths() -> (PathBuf, PathBuf) {
    let var = |n: &str| PathBuf::from(std::env::var(n).unwrap_or_else(|_| panic!("{n} is not set")));
    (var("SQUISHDB_STORAGE_FAULT_DB"), var("SQUISHDB_STORAGE_FAULT_ACK"))
}

#[test]
#[ignore = "run by scripts/storage_faults_linux.sh"]
fn storage_fault_setup() {
    create_tables(&storage_fault_paths().0, 1, true);
}

/// Checks a copy, so a full disk cannot fail the check itself.
#[test]
#[ignore = "run by scripts/storage_faults_linux.sh"]
fn storage_fault_verify() {
    let (db, ack) = storage_fault_paths();
    let dir = temp_dir("storage_fault");
    let copy = dir.join("copy.sqdb");
    for suffix in ["", "-wal"] {
        let src = PathBuf::from(format!("{}{}", db.display(), suffix));
        if src.exists() {
            std::fs::copy(&src, format!("{}{}", copy.display(), suffix)).unwrap();
        }
    }
    let acked = last_ack(&ack);
    let first = verify(&copy, 1, &[acked], 0)[0];
    assert_eq!(verify(&copy, 1, &[acked], 1)[0], first, "state changed between two opens");
    let mut db = Database::open_with_options(&copy, opts(true)).unwrap();
    db.execute(&tx_sql(0, first + 1)).unwrap();
    drop(db);
    assert_eq!(verify(&copy, 1, &[first + 1], 2)[0], first + 1);
    eprintln!("storage fault: acknowledged tx {}, recovered tx {}", acked, first);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn kill_single_writer_no_sync() {
    if std::env::var("SQUISHDB_CRASH_CHILD").is_ok() {
        return;
    }
    run_kill_rounds("single_nosync", 1, false, false);
}

#[test]
fn kill_single_writer_sync_wal() {
    if std::env::var("SQUISHDB_CRASH_CHILD").is_ok() {
        return;
    }
    run_kill_rounds("single_sync", 1, false, true);
}

#[test]
fn kill_two_mvcc_writer_processes() {
    if std::env::var("SQUISHDB_CRASH_CHILD").is_ok() {
        return;
    }
    run_kill_rounds("mvcc_two", 2, true, false);
}
