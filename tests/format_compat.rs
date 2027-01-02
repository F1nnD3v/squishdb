//! Upgrades of files written by earlier releases, following docs/FILE_FORMAT.md.
//!
//! `tests/fixtures/format` holds the files and `scripts/format_compat.py` wrote them.
//! The expected rows come from that script's own model, not from SquishDB.

use std::path::{Path, PathBuf};

use squishdb::storage::{StorageFile, FORMAT_VERSION, SUPERBLOCK_SIZE};
use squishdb::types::Value;
use squishdb::{Database, DbOptions, QueryResult, SharedDatabase};

struct Fixture {
    name: &'static str,
    format: u32,
    events: i64,
}

const fn fixture(name: &'static str, format: u32, events: i64) -> Fixture {
    Fixture { name, format, events }
}

const FIXTURES: &[Fixture] = &[
    fixture("v0.4.0-alpha.1", 4, 4200),
    fixture("v0.4.0-alpha.1-wal", 4, 200),
    fixture("v0.5.0-alpha.1", 5, 4200),
    fixture("v0.5.0-alpha.1-wal", 5, 200),
    fixture("v0.5.0-alpha.2", 5, 4200),
    fixture("v0.5.0-alpha.2-wal", 5, 200),
    fixture("v0.5.0-alpha.3", 5, 4200),
    fixture("v0.5.0-alpha.3-wal", 5, 200),
    fixture("v0.5.0-alpha.3-page64", 5, 200),
    fixture("v0.6.0-alpha.1", 5, 4200),
    fixture("v0.6.0-alpha.1-wal", 5, 200),
    fixture("v0.6.0-alpha.2", 5, 4200),
    fixture("v0.6.0-alpha.2-wal", 5, 200),
    fixture("v0.6.0-alpha.3", 5, 4200),
    fixture("v0.6.0-alpha.3-wal", 5, 200),
    fixture("v0.6.0-alpha.4", 5, 4200),
    fixture("v0.6.0-alpha.4-wal", 5, 200),
    fixture("v0.6.0-alpha.5", 5, 4200),
    fixture("v0.6.0-alpha.5-wal", 5, 200),
    fixture("v0.6.0-alpha.6", 5, 4200),
    fixture("v0.6.0-alpha.6-wal", 5, 200),
    fixture("v0.6.0-alpha.7", 5, 4200),
    fixture("v0.6.0-alpha.7-wal", 5, 200),
];

const SLOT: usize = SUPERBLOCK_SIZE as usize;
const HEADER: usize = SLOT * 2;
const GENERATION: std::ops::Range<usize> = 12..20;

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/format")
        .join(name)
}

fn wal_of(db: &Path) -> PathBuf {
    PathBuf::from(format!("{}-wal", db.display()))
}

/// Main file and WAL. A missing WAL reads as empty.
#[derive(Clone, PartialEq)]
struct Image {
    db: Vec<u8>,
    wal: Vec<u8>,
}

impl Image {
    fn read(path: &Path) -> Image {
        Image {
            db: std::fs::read(path).unwrap(),
            wal: std::fs::read(wal_of(path)).unwrap_or_default(),
        }
    }

    fn of(f: &Fixture) -> Image {
        Image::read(&fixture_path(&format!("{}.sqdb", f.name)))
    }

    fn write(&self, path: &Path) {
        std::fs::write(path, &self.db).unwrap();
        let _ = std::fs::remove_file(wal_of(path));
        if !self.wal.is_empty() {
            std::fs::write(wal_of(path), &self.wal).unwrap();
        }
    }

    fn slot(&self, i: usize) -> &[u8] {
        &self.db[i * SLOT..(i + 1) * SLOT]
    }

    fn generation(&self, i: usize) -> u64 {
        u64::from_le_bytes(self.slot(i)[GENERATION].try_into().unwrap())
    }

    fn newest(&self) -> usize {
        (self.generation(1) > self.generation(0)) as usize
    }

    /// Edits a superblock and gives it a valid CRC32 again.
    fn edit_slot(&mut self, i: usize, edit: impl FnOnce(&mut [u8])) {
        let slot = &mut self.db[i * SLOT..(i + 1) * SLOT];
        edit(slot);
        let crc = crc32fast::hash(&slot[..508]);
        slot[508..].copy_from_slice(&crc.to_le_bytes());
    }
}

struct Dir(PathBuf);

impl Dir {
    fn new(tag: &str) -> Dir {
        let p = std::env::temp_dir().join(format!("squishdb_format_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }

    fn db(&self) -> PathBuf {
        self.0.join("t.sqdb")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn opts() -> DbOptions {
    DbOptions {
        page_rows: 64,
        parallel_workers: 1,
        ..DbOptions::default()
    }
}

fn cell(v: &Value) -> String {
    let hex = |b: &[u8]| b.iter().map(|x| format!("{:02x}", x)).collect::<String>();
    match v {
        Value::Null => "N".into(),
        Value::Integer(i) => format!("I{}", i),
        Value::Real(f) => format!("R{:016x}", f.to_bits()),
        Value::Text(s) => format!("T{}", hex(s.as_bytes())),
        Value::Blob(b) => format!("B{}", hex(b)),
    }
}

/// Rows of the `events` table after the whole fixture history.
fn events(n: i64) -> Vec<String> {
    let row = |id: i64, ts: i64, kind: Option<&str>, amount: Option<f64>, code: String| {
        let kind = kind.map_or(Value::Null, |k| Value::Text(k.into()));
        let amount = amount.map_or(Value::Null, Value::Real);
        [Value::Integer(id), Value::Integer(ts), kind, amount, Value::Text(code)]
            .iter()
            .map(cell)
            .collect::<Vec<_>>()
            .join("\t")
    };
    let mut out = Vec::new();
    for i in (1..=n).filter(|i| *i != 7 && !(101..=110).contains(i)) {
        let kind = match i {
            5 => Some("edit"),
            _ if i % 11 == 0 => None,
            _ => Some(["login", "view", "buy"][(i % 3) as usize]),
        };
        let amount = if i == 5 { -1.5 } else { i as f64 * 0.25 };
        let code = if i == 6 { "patched".into() } else { format!("c{:05}", i) };
        out.push(row(i, 1_700_000_000 + i * 60, kind, Some(amount), code));
    }
    out.push(row(1_000_001, 1, Some("late"), Some(0.5), "late1".into()));
    out.push(row(1_000_002, 2, None, None, "late2".into()));
    out.push(row(1_000_004, 4, Some("late"), Some(0.1), "late4".into()));
    out
}

fn rows_in(db: &mut Database, table: &str) -> Vec<String> {
    let mut rows = db.scan_all(table).unwrap();
    rows.sort_by_key(|r| r.rowid);
    rows.iter()
        .map(|r| r.values.iter().map(cell).collect::<Vec<_>>().join("\t"))
        .collect()
}

fn ids(db: &mut Database, sql: &str) -> Vec<i64> {
    let mut out = Vec::new();
    for r in db.execute(sql).unwrap() {
        if let QueryResult::Rows { rows, .. } = r {
            out.extend(rows.iter().map(|row| match row[0] {
                Value::Integer(i) => i,
                ref other => panic!("{}: {:?}", sql, other),
            }));
        }
    }
    out.sort_unstable();
    out
}

/// Runs an indexed query and checks that it used `index`.
fn indexed(db: &mut Database, index: &str, sql: &str) -> Vec<i64> {
    let plan = format!("{:?}", db.execute(&format!("EXPLAIN {}", sql)).unwrap());
    assert!(plan.contains(index), "{} did not use {}: {}", sql, index, plan);
    ids(db, sql)
}

fn expected_tsv() -> String {
    std::fs::read_to_string(fixture_path("expected.tsv")).unwrap()
}

fn assert_contents(db: &mut Database, f: &Fixture, what: &str) {
    let tsv = expected_tsv();
    let mut tables = vec!["events", "scalars"];
    if f.format >= 5 {
        tables.extend(["child", "parent"]);
    }
    let mut names = db.table_names();
    names.sort();
    tables.sort();
    assert_eq!(names, tables, "{}: tables", what);
    for t in tables {
        let want: Vec<String> = match t {
            "events" => events(f.events),
            _ => tsv
                .lines()
                .filter_map(|l| l.strip_prefix(t)?.strip_prefix('\t'))
                .map(String::from)
                .collect(),
        };
        assert!(rows_in(db, t) == want, "{}: table {} differs", what, t);
    }

    let by_code = |code: &str| format!("SELECT id FROM events WHERE code = '{}'", code);
    for i in [1, 6, 7, 100, 101, 110, 111, 199, f.events - 1, f.events] {
        let want = if [6, 7, 101, 110].contains(&i) { vec![] } else { vec![i] };
        let got = indexed(db, "events_code", &by_code(&format!("c{:05}", i)));
        assert_eq!(got, want, "{}: code of row {}", what, i);
    }
    for (code, want) in [("patched", vec![6]), ("late4", vec![1_000_004]), ("gone", vec![])] {
        assert_eq!(indexed(db, "events_code", &by_code(code)), want, "{}: {}", what, code);
    }
    let login: Vec<i64> = (1..=f.events)
        .filter(|i| i % 3 == 0 && i % 11 != 0 && !(101..=110).contains(i))
        .collect();
    let got = indexed(db, "events_kind", "SELECT id FROM events WHERE kind = 'login'");
    assert_eq!(got, login, "{}: login", what);
    let q = "SELECT id FROM scalars WHERE i = -9223372036854775808";
    assert_eq!(indexed(db, "scalars_i", q), [3], "{}", what);
    assert_eq!(indexed(db, "scalars_t", "SELECT id FROM scalars WHERE t = 'nan'"), [9], "{}", what);

    if f.format >= 5 {
        let q = "SELECT id FROM child WHERE parent_id = 1 AND qty > 5";
        assert_eq!(indexed(db, "child_pq", q), [2], "{}", what);
        assert_eq!(indexed(db, "parent_name", "SELECT id FROM parent WHERE name = 'two'"), [0i64; 0], "{}", what);
        assert!(db.table_schema("child").unwrap().col_index("remark").is_some(), "{}", what);
    }
}

fn open_and_check(path: &Path, f: &Fixture, what: &str) {
    let before = Image::read(path);
    let mut ro = Database::open_readonly(path).unwrap_or_else(|e| panic!("{}: read-only: {}", what, e));
    assert_contents(&mut ro, f, &format!("{} (read-only)", what));
    drop(ro);
    assert!(Image::read(path) == before, "{}: a read-only open changed the file", what);

    let mut rw = Database::open_with_options(path, opts()).unwrap_or_else(|e| panic!("{}: {}", what, e));
    assert_contents(&mut rw, f, what);
}

#[test]
fn legacy_files_open_read_only_without_changing_bytes() {
    let dir = Dir::new("readonly");
    let path = dir.db();
    for f in FIXTURES {
        Image::of(f).write(&path);
        let before = Image::read(&path);
        let mut db = Database::open_readonly(&path).unwrap();
        assert_eq!(db.format_version(), f.format);
        assert_contents(&mut db, f, f.name);
        assert!(db.execute("DELETE FROM events").is_err());
        drop(db);
        assert!(Image::read(&path) == before, "{} changed", f.name);
    }
}

#[test]
fn legacy_files_upgrade_accept_writes_and_reopen() {
    let dir = Dir::new("upgrade");
    let path = dir.db();
    for f in FIXTURES {
        let original = Image::of(f);
        original.write(&path);

        // The open alone does not touch the main file. The first checkpoint upgrades it.
        let mut db = Database::open_with_options(&path, opts()).unwrap();
        assert!(Image::read(&path) == original, "{}: open wrote to the file", f.name);
        assert_eq!(db.upgrade_format().unwrap(), f.format < FORMAT_VERSION);
        assert_eq!(db.format_version(), FORMAT_VERSION);
        assert_contents(&mut db, f, &format!("{} upgraded", f.name));
        drop(db);
        if f.format < FORMAT_VERSION {
            // An older reader that ignores newer superblocks must not find the old one.
            let after = Image::read(&path);
            for i in 0..2 {
                assert_eq!(&after.slot(i)[..8], b"SQSHDB05", "{} slot {}", f.name, i);
            }
        }

        let mut db = Database::open_with_options(&path, opts()).unwrap();
        assert_contents(&mut db, f, &format!("{} reopened", f.name));
        db.execute(
            "CREATE TABLE added (id INTEGER PRIMARY KEY, e INTEGER REFERENCES events(id), q INTEGER CHECK (q > 0));
             CREATE INDEX added_eq ON added (e, q DESC);
             INSERT INTO added VALUES (1, 6, 3), (2, 6, 4);
             INSERT INTO events VALUES (2000000, 9, 'new', -0.0, 'new');
             UPDATE scalars SET t = 'changed' WHERE id = 10;",
        )
        .unwrap();
        for bad in [
            "INSERT INTO added VALUES (3, 7, 1)",
            "INSERT INTO added VALUES (3, 6, 0)",
            "INSERT INTO events VALUES (6, 0, 'dup', 0.0, 'dup')",
        ] {
            assert!(db.execute(bad).is_err(), "{}: {}", f.name, bad);
        }
        if f.format >= 5 {
            for bad in [
                "INSERT INTO parent VALUES (9, 'one')",
                "INSERT INTO child VALUES (9, 2, 1, 'no parent')",
                "INSERT INTO child VALUES (9, 1, 0, 'qty')",
            ] {
                assert!(db.execute(bad).is_err(), "{}: {}", f.name, bad);
            }
        }
        drop(db);

        for vacuum in [false, true] {
            let mut db = Database::open_with_options(&path, opts()).unwrap();
            if vacuum {
                db.vacuum().unwrap();
            }
            let what = format!("{} vacuum={}", f.name, vacuum);
            let mut want = events(f.events);
            want.push(["I2000000", "I9", "T6e6577", "R8000000000000000", "T6e6577"].join("\t"));
            assert!(rows_in(&mut db, "events") == want, "{}", what);
            assert_eq!(indexed(&mut db, "events_code", "SELECT id FROM events WHERE code = 'new'"), [2_000_000]);
            assert_eq!(indexed(&mut db, "events_code", "SELECT id FROM events WHERE code = 'patched'"), [6]);
            assert_eq!(indexed(&mut db, "added_eq", "SELECT id FROM added WHERE e = 6 AND q > 3"), [2]);
            assert_eq!(indexed(&mut db, "scalars_t", "SELECT id FROM scalars WHERE t = 'changed'"), [10]);
            assert_eq!(indexed(&mut db, "scalars_t", "SELECT id FROM scalars WHERE t = 'nan payload'"), [0i64; 0]);
        }
    }
}

#[test]
fn shared_database_upgrades_a_v4_file_with_a_pending_wal() {
    let dir = Dir::new("shared");
    let path = dir.db();
    let f = &FIXTURES[1];
    let original = Image::of(f);
    original.write(&path);

    let shared = SharedDatabase::open_with_options(&path, opts()).unwrap();
    shared
        .connect()
        .execute("INSERT INTO events VALUES (3000000, 0, 'mvcc', 0.0, 'mvcc')")
        .unwrap();
    drop(shared);
    // No checkpoint ran, so the file is still v4 and its WAL holds v4 and current frames.
    let mixed = Image::read(&path);
    assert!(mixed.db == original.db && mixed.wal.starts_with(&original.wal));

    let shared = SharedDatabase::open_with_options(&path, opts()).unwrap();
    shared.checkpoint().unwrap();
    assert_eq!(shared.format_version(), FORMAT_VERSION);
    drop(shared);

    let mut db = Database::open_with_options(&path, opts()).unwrap();
    db.execute("DELETE FROM events WHERE code = 'mvcc'").unwrap();
    assert_contents(&mut db, f, "after the shared upgrade");
}

/// Rebuilds the file as it stood at each step of a checkpoint and reopens it. The steps are
/// pages and catalog, inactive superblock, second superblock (upgrades only), WAL truncation.
#[test]
fn interrupted_upgrades_keep_every_committed_row() {
    let dir = Dir::new("interrupted");
    let path = dir.db();
    for f in FIXTURES.iter().filter(|f| f.events == 200) {
        let before = Image::of(f);
        before.write(&path);
        let mut db = Database::open_with_options(&path, opts()).unwrap();
        db.checkpoint().unwrap();
        drop(db);
        let after = Image::read(&path);
        let old = before.newest();

        let mut cuts: Vec<usize> = (HEADER..after.db.len()).step_by(211).collect();
        cuts.push(after.db.len());
        let mut images: Vec<(String, Image)> = Vec::new();
        for cut in cuts {
            let mut img = before.clone();
            img.db.resize(img.db.len().max(cut), 0);
            img.db[HEADER..cut].copy_from_slice(&after.db[HEADER..cut]);
            images.push((format!("{} body cut at {}", f.name, cut), img));
        }
        let mut full = images.last().unwrap().1.clone();
        full.db.truncate(after.db.len());
        for slot in [1 - old, old] {
            let at = slot * SLOT;
            for cut in [1, 8, 13, 24, 36, 60, 300, 509, 511, SLOT] {
                let mut img = full.clone();
                img.db[at..at + cut].copy_from_slice(&after.db[at..at + cut]);
                images.push((format!("{} slot {} cut at {}", f.name, slot, cut), img));
            }
            full.db[at..at + SLOT].copy_from_slice(after.slot(slot));
        }
        assert!(full.db == after.db);

        for (what, img) in images {
            img.write(&path);
            open_and_check(&path, f, &what);
            // The writable handle closed, so the upgrade has finished. It must hold.
            open_and_check(&path, f, &format!("{}, second open", what));
        }
    }
}

/// Commits made after a checkpoint carry its generation. If its superblock is then damaged,
/// opening the previous generation would drop them, so the open must fail instead.
#[test]
fn damaged_newest_superblock_does_not_hide_newer_commits() {
    let dir = Dir::new("newer_commits");
    let path = dir.db();
    for f in FIXTURES {
        Image::of(f).write(&path);
        let mut db = Database::open_with_options(&path, opts()).unwrap();
        for sql in ["DELETE FROM scalars WHERE id = 1", "DELETE FROM scalars WHERE id = 2"] {
            db.execute(sql).unwrap();
            db.checkpoint().unwrap();
        }
        db.execute("DELETE FROM scalars WHERE id = 3").unwrap();
        let mut img = Image::read(&path);
        drop(db);
        assert!(!img.wal.is_empty());
        let newest = img.newest();
        img.db[newest * SLOT + 100] ^= 1;
        assert_refused(&path, &img, "exceeds database generation", f.name);
    }
}

fn assert_refused(path: &Path, img: &Image, message: &str, what: &str) {
    img.write(path);
    let errors = [
        Database::open_readonly(path).err(),
        Database::open(path).err(),
        SharedDatabase::open(path).err(),
    ];
    for (mode, err) in ["read-only", "read-write", "shared"].iter().zip(errors) {
        let err = err.unwrap_or_else(|| panic!("{}: {} open succeeded", what, mode)).to_string();
        assert!(err.contains(message), "{}: {}: {}", what, mode, err);
    }
    assert!(Image::read(path) == *img, "{}: a refused open changed the file", what);
}

#[test]
fn unknown_formats_and_tags_are_refused_without_changes() {
    let dir = Dir::new("future");
    let path = dir.db();
    for f in FIXTURES {
        let img = Image::of(f);
        let newest = img.newest();
        let next_generation = img.generation(newest) + 1;

        // An upgrade by a later release: the new version sits in one slot, or in both.
        let mut future = img.clone();
        for slot in [1 - newest, newest] {
            future.edit_slot(slot, |s| {
                s[..8].copy_from_slice(b"SQSHDB06");
                s[8..12].copy_from_slice(&6u32.to_le_bytes());
                s[GENERATION].copy_from_slice(&next_generation.to_le_bytes());
            });
            assert_refused(&path, &future, "v6 is newer than supported", f.name);
        }

        // Tags no released writer uses. An older generation exists and must not be served.
        let mut codec = img.clone();
        codec.edit_slot(newest, |s| s[36] = 9);
        assert_refused(&path, &codec, "Unknown compression algorithm tag: 9", f.name);

        // An uncompressed catalog with one column of type 9.
        let mut raw: Vec<u8> = if f.format == 5 { vec![5] } else { vec![] };
        raw.extend([1, 1, 1, b'a', 2, 0, 1, 1, b'b', 9, 0, 0, 0, 0, 0]);
        let mut catalog = img.clone();
        let at = catalog.db.len() as u64;
        catalog.db.extend(&raw);
        catalog.edit_slot(newest, |s| {
            s[20..28].copy_from_slice(&at.to_le_bytes());
            s[28..32].copy_from_slice(&(raw.len() as u32).to_le_bytes());
            s[32..36].copy_from_slice(&(raw.len() as u32).to_le_bytes());
            s[36] = 0;
            s[40..44].copy_from_slice(&crc32fast::hash(&raw).to_le_bytes());
        });
        assert_refused(&path, &catalog, "Unknown column type tag: 9", f.name);

        // A WAL record type this version does not know.
        let mut wal = img.clone();
        let mut frame = b"SQWL".to_vec();
        frame.extend(wal.generation(newest).to_le_bytes());
        frame.extend(2u32.to_le_bytes());
        let payload = [1u8, 200];
        let crc = crc32fast::hash(&[&frame[..], &payload[..]].concat());
        frame.extend(crc.to_le_bytes());
        frame.extend(payload);
        wal.wal.extend(frame);
        assert_refused(&path, &wal, "Unknown WAL op tag: 200", f.name);
    }
}

#[test]
fn unknown_page_codec_fails_the_query() {
    let dir = Dir::new("page_codec");
    let path = dir.db();
    // Its pages have fewer than 128 rows, so the row count below takes one byte.
    let f = FIXTURES.iter().find(|f| f.name == "v0.5.0-alpha.3-page64").unwrap();
    let mut img = Image::of(f);
    img.write(&path);
    let (_, catalog) = StorageFile::open_readonly(&path).unwrap();
    let events = catalog.tables.iter().find(|t| t.schema.name == "events").unwrap();
    let at = events.pages[0].offset as usize;
    let len = u32::from_le_bytes(img.db[at..at + 4].try_into().unwrap()) as usize;
    // Row count and column count take one byte each, then the rowid chunk starts with its codec.
    img.db[at + 8 + 2] = 9;
    let crc = crc32fast::hash(&img.db[at + 8..at + 8 + len]);
    img.db[at + 4..at + 8].copy_from_slice(&crc.to_le_bytes());
    img.write(&path);

    let mut db = Database::open_readonly(&path).unwrap();
    let err = db.execute("SELECT kind, COUNT(*) FROM events GROUP BY kind").unwrap_err().to_string();
    assert!(err.contains("Unknown compression algorithm tag: 9"), "{}", err);
    assert!(db.execute("SELECT * FROM parent").is_ok(), "other tables stay readable");
    drop(db);
    assert!(Image::read(&path) == img);
}

/// The same scalars written by the current build. `scripts/format_compat.py check` opens
/// files from the current build with every published release.
#[test]
fn current_writer_round_trips_every_scalar() {
    let dir = Dir::new("current");
    let path = dir.db();
    let source = dir.0.join("source.sqdb");
    Image::of(FIXTURES.last().unwrap()).write(&source);
    let rows = Database::open_readonly(&source).unwrap().scan_all("scalars").unwrap();

    let mut db = Database::open_with_options(&path, DbOptions { page_rows: 3, ..opts() }).unwrap();
    db.execute("CREATE TABLE scalars (id INTEGER PRIMARY KEY, i INTEGER, r REAL, t TEXT, b BLOB, extra TEXT)")
        .unwrap();
    db.insert_batch("scalars", rows.into_iter().map(|r| r.values).collect()).unwrap();
    drop(db);

    let mut db = Database::open_readonly(&path).unwrap();
    assert_eq!(db.format_version(), FORMAT_VERSION);
    assert!(db.stats().unwrap().tables[0].page_count > 1);
    let tsv = expected_tsv();
    let want: Vec<&str> = tsv.lines().filter_map(|l| l.strip_prefix("scalars\t")).collect();
    assert_eq!(rows_in(&mut db, "scalars"), want);
}
