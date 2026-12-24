//! End-to-end tests of `squishdb migrate --verify`. The real SQLite writes every source file.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use squishdb::{Database, QueryResult};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("squishdb_mv_{}_{}", std::process::id(), name));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn python(script: &str, path: &Path) {
    let run = |py: &str| Command::new(py).args(["-c", script]).arg(path).status();
    let status = run("python").or_else(|_| run("python3"));
    assert!(status.expect("Python with sqlite3 is required").success());
}

fn sqlite(path: &Path, sql: &str) {
    let script = "import sqlite3, sys\nc = sqlite3.connect(sys.argv[1])\nc.executescript('''SQL''')\nc.close()";
    python(&script.replace("SQL", sql), path);
}

fn migrate(src: &Path, dst: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_squishdb"))
        .arg("migrate")
        .args([src, dst])
        .arg("--verify")
        .args(extra)
        .output()
        .unwrap()
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn query(db: &mut Database, sql: &str) -> String {
    let out = db.execute(sql).unwrap();
    let Some(QueryResult::Rows { rows, .. }) = out.last() else {
        panic!("no rows for {sql}");
    };
    let cells = rows.iter().flatten().map(|v| v.to_string());
    cells.collect::<Vec<_>>().join("|")
}

/// Committed rows only in the WAL, overflow pages, composite keys, repeated rows, BLOBs, Unicode,
/// NULLs, `WITHOUT ROWID`, foreign keys, and more than one destination page per table.
const FIXTURE: &str = r#"
import os, sqlite3, sys
c = sqlite3.connect(sys.argv[1], isolation_level=None)
c.execute("PRAGMA page_size = 1024")
c.execute("PRAGMA journal_mode = WAL")
c.executescript("""
CREATE TABLE devices (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);
CREATE TABLE readings (id INTEGER PRIMARY KEY, device_id INTEGER NOT NULL REFERENCES devices(id),
                       ts INTEGER NOT NULL, temp REAL, note TEXT);
CREATE INDEX by_device ON readings (device_id, ts DESC);
CREATE TABLE log (word TEXT, n INTEGER, raw BLOB);
CREATE TABLE tags (label TEXT, k INTEGER, region TEXT, raw BLOB, PRIMARY KEY (region, k)) WITHOUT ROWID;
""")
c.execute("BEGIN")
c.executemany("INSERT INTO devices VALUES (?, ?)", [(i, f"dev-{i}-\u00e9\U0001f600") for i in range(7)])
c.executemany("INSERT INTO readings VALUES (?, ?, ?, ?, ?)",
    ((i, i % 7, 10**9 - i, None if i % 5 == 0 else i / 4, "\u4e2d" * (i % 9)) for i in range(40000)))
c.executemany("INSERT INTO log VALUES (?, ?, ?)", [("same", None, b"\x00\xff")] * 500 + [(None, 1, b"")] * 3)
c.executemany("INSERT INTO tags VALUES (?, ?, ?, ?)",
    [(f"t{k}", k, r, bytes((k + j) % 251 for j in range(5000))) for r in ("us", "eu") for k in range(40)])
c.execute("COMMIT")
c.execute("PRAGMA wal_checkpoint(TRUNCATE)")
c.execute("PRAGMA wal_autocheckpoint = 0")
c.execute("INSERT INTO log VALUES ('only in the WAL', 7, zeroblob(9000))")
c.execute("UPDATE readings SET temp = -1.5 WHERE id = 39999")
c.execute("BEGIN")
c.execute("INSERT INTO log VALUES ('uncommitted', 8, NULL)")
os._exit(0)
"#;

#[test]
fn full_fixture_with_committed_wal_is_verified() {
    let dir = temp_dir("full");
    let (src, dst) = (dir.join("src.sqlite"), dir.join("dst.sqdb"));
    python(FIXTURE, &src);
    let wal = dir.join("src.sqlite-wal");
    let before = (std::fs::read(&src).unwrap(), std::fs::read(&wal).unwrap());
    assert!(!before.1.is_empty(), "the fixture must leave a WAL");

    let out = migrate(&src, &dst, &["--cluster", "readings:device_id,ts"]);
    let report = text(&out);
    assert_eq!(out.status.code(), Some(0), "{report}");
    for line in [
        "readings: verified, 40000 source rows, 40000 destination rows",
        "log: verified, 504 source rows, 504 destination rows",
        "tags: verified, 80 source rows, 80 destination rows",
        &format!("source WAL {} bytes", before.1.len()),
        "Verified: every row and index entry matches",
    ] {
        assert!(report.contains(line), "missing {line:?} in {report}");
    }
    assert_eq!(before, (std::fs::read(&src).unwrap(), std::fs::read(&wal).unwrap()));

    // Values that the fixture script defines, independent of the SQLite reader in this crate.
    let mut db = Database::open_readonly(&dst).unwrap();
    assert_eq!(query(&mut db, "SELECT n FROM log WHERE word = 'only in the WAL'"), "7");
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM log WHERE word = 'uncommitted'"), "0");
    assert_eq!(query(&mut db, "SELECT COUNT(*) FROM log WHERE word = 'same'"), "500");
    assert_eq!(query(&mut db, "SELECT temp, note FROM readings WHERE id = 39999"), "-1.5|中中中");
    assert_eq!(query(&mut db, "SELECT name FROM devices WHERE id = 3"), "dev-3-é😀");
    let blob: String = (0..5000).map(|j| format!("{:02X}", (9 + j) % 251)).collect();
    assert_eq!(
        query(&mut db, "SELECT raw FROM tags WHERE region = 'eu' AND k = 9"),
        format!("X'{blob}'")
    );
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn values_that_the_column_type_cannot_hold_fail_verification() {
    let cases = [
        // SQLite keeps text in an INTEGER column. The import stores NULL.
        ("CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1), ('private');", "\"a\""),
        // NUMERIC maps to REAL, which cannot hold 2^53 + 1.
        ("CREATE TABLE t (a NUMERIC); INSERT INTO t VALUES (9007199254740993);", "\"a\""),
        ("CREATE TABLE t (a TEXT); INSERT INTO t VALUES (CAST(x'ff41' AS TEXT));", "\"a\""),
        // The older row relies on a default that the import cannot parse and loads as NULL.
        (
            "CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1); ALTER TABLE t ADD b INTEGER DEFAULT 0x10;",
            "\"b\"",
        ),
    ];
    let dir = temp_dir("lossy");
    let dst = dir.join("dst.sqdb");
    std::fs::write(&dst, b"previous destination").unwrap();
    for (i, (sql, column)) in cases.iter().enumerate() {
        let src = dir.join(format!("{i}.sqlite"));
        sqlite(&src, sql);
        let src_bytes = std::fs::read(&src).unwrap();
        let out = migrate(&src, &dst, &[]);
        let report = text(&out);
        assert_eq!(out.status.code(), Some(2), "{sql}: {report}");
        assert!(report.contains(&format!("column {column}: 1 source values do not fit")), "{report}");
        assert!(!report.contains("private"), "report leaks a value: {report}");
        assert_eq!(std::fs::read(&dst).unwrap(), b"previous destination");
        assert_eq!(std::fs::read(&src).unwrap(), src_bytes);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unsupported_objects_are_listed_and_change_the_exit_code() {
    let dir = temp_dir("skipped");
    let (src, dst) = (dir.join("src.sqlite"), dir.join("dst.sqdb"));
    sqlite(
        &src,
        "CREATE TABLE t (id INTEGER PRIMARY KEY AUTOINCREMENT, a TEXT COLLATE NOCASE, b INTEGER,
                         c INTEGER AS (b + 1), d TEXT DEFAULT (lower(\"X\")), UNIQUE (a, b));
         INSERT INTO t (a, b) VALUES (\"x\", 1), (\"y\", 2);
         DELETE FROM t WHERE id = 2;
         CREATE INDEX partial ON t (a) WHERE b > 1;
         CREATE INDEX plain ON t (b);
         CREATE VIEW v AS SELECT a FROM t;
         CREATE TRIGGER trg AFTER INSERT ON t BEGIN SELECT 1; END;"
            .replace('"', "\\'")
            .as_str(),
    );
    let out = migrate(&src, &dst, &[]);
    let report = text(&out);
    assert_eq!(out.status.code(), Some(3), "{report}");
    for item in [
        "AUTOINCREMENT counter of table \"t\"",
        "collation of column \"t\".\"a\"",
        "generated column \"t\".\"c\"",
        "DEFAULT of column \"t\".\"d\"",
        "UNIQUE (a, b) on table \"t\"",
        "partial or expression index \"partial\"",
        "view \"v\"",
        "trigger \"trg\"",
    ] {
        assert!(report.contains(&format!("not migrated: {item}\n")), "missing {item} in {report}");
    }
    assert!(!report.contains("\"plain\""), "{report}");
    assert!(report.contains("Verified with exceptions"), "{report}");
    assert!(!report.contains("Verified: "), "{report}");
    assert_eq!(Database::open_readonly(&dst).unwrap().count_rows("t").unwrap(), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unusable_source_or_destination_is_an_error() {
    let dir = temp_dir("unusable");
    let (src, dst) = (dir.join("src.sqlite"), dir.join("dst.sqdb"));
    sqlite(&src, "CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1);");
    let fails = |dst: &Path, message: &str| {
        let out = migrate(&src, dst, &[]);
        let report = text(&out);
        assert_eq!(out.status.code(), Some(1), "{report}");
        assert!(report.contains(message), "missing {message:?} in {report}");
    };

    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    journal.resize(512, 0);
    std::fs::write(dir.join("src.sqlite-journal"), &journal).unwrap();
    fails(&dst, ".backup");
    // `journal_mode = PERSIST` leaves a journal with a zeroed header after each commit.
    std::fs::write(dir.join("src.sqlite-journal"), [0u8; 512]).unwrap();
    assert_eq!(migrate(&src, &dst, &[]).status.code(), Some(0));

    let wal = dir.join("src.sqlite-wal");
    fails(&wal, "must be different");
    assert!(!wal.exists());

    let mut db = Database::open(&dst).unwrap();
    fails(&dst, "busy");
    assert_eq!(query(&mut db, "SELECT a FROM t"), "1");
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}
