//! `check_database` and `squishdb check` on clean, recoverable, and damaged files.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};

use squishdb::pax::CompressionProfile;
use squishdb::storage::{Catalog, StorageFile};
use squishdb::types::{Error, Value};
use squishdb::{check_database, CheckOutcome, CheckReport, Database, DbOptions, QueryResult, SharedDatabase};

fn dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("squishdb_integrity_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn wal_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push("-wal");
    PathBuf::from(s)
}

fn open(path: &Path) -> Database {
    let opts = DbOptions {
        page_rows: 32,
        auto_checkpoint_rows: 1_000_000,
        ..DbOptions::default()
    };
    Database::open_with_options(path, opts).unwrap()
}

/// Two checkpoints, both index kinds, NULL keys, deleted slots, and an added column.
fn build(path: &Path) -> Database {
    let mut db = open(path);
    db.execute(
        "CREATE TABLE a (id INTEGER PRIMARY KEY, k TEXT, v REAL, n INTEGER, rare BLOB) CLUSTER BY (k);
         CREATE TABLE empty_table (x TEXT);
         CREATE INDEX a_nk ON a (n DESC, k);
         CREATE INDEX a_hash ON a USING HASH (k);",
    )
    .unwrap();
    for i in 0..200i64 {
        let n = if i % 9 == 0 { "NULL".into() } else { (i * 7919 % 1000).to_string() };
        let k = if i % 11 == 0 { "NULL".into() } else { format!("'k{}'", i % 23) };
        db.execute(&format!("INSERT INTO a VALUES ({i}, {k}, {i}.25, {n}, X'{:02x}ff');", i % 256))
            .unwrap();
    }
    db.checkpoint().unwrap();
    db.execute(
        "DELETE FROM a WHERE id BETWEEN 40 AND 60;
         UPDATE a SET n = -5 WHERE id < 10;
         ALTER TABLE a ADD COLUMN extra INTEGER DEFAULT 7;
         CREATE INDEX a_extra ON a (extra, v);",
    )
    .unwrap();
    db.checkpoint().unwrap();
    db
}

fn built(tag: &str) -> PathBuf {
    let path = dir(tag).join("db.sqdb");
    drop(build(&path));
    path
}

fn full(path: &Path) -> CheckReport {
    check_database(path, true).unwrap()
}

/// Runs both modes and asserts success without any change to the main file or WAL.
fn assert_clean(path: &Path) -> CheckReport {
    let files = || (std::fs::read(path).unwrap(), std::fs::read(wal_of(path)).ok());
    let before = files();
    let s = check_database(path, false).unwrap();
    assert_eq!(s.outcome(), CheckOutcome::StructureOk, "{}", s);
    let r = full(path);
    assert_eq!(r.outcome(), CheckOutcome::Verified, "{}", r);
    assert_eq!(r.checked.indexes_matched, r.checked.indexes);
    assert!(files() == before, "the check changed the database files");
    r
}

#[track_caller]
fn assert_problem(r: &CheckReport, object: &str, detail: &str) {
    assert_eq!(r.outcome(), CheckOutcome::Corrupt, "{}", r);
    assert!(
        r.problems.iter().any(|p| p.object.contains(object) && p.detail.contains(detail)),
        "no problem '{}: {}' in:\n{}",
        object,
        detail,
        r
    );
}

fn flip(path: &Path, offset: u64) {
    let mut b = std::fs::read(path).unwrap();
    b[offset as usize] ^= 0x10;
    std::fs::write(path, b).unwrap();
}

/// Commits an edited catalog, so every checksum is right and only the content is wrong.
fn edit_catalog(path: &Path, edit: impl FnOnce(&mut StorageFile, &mut Catalog)) {
    let (mut sf, mut cat) = StorageFile::open(path).unwrap();
    edit(&mut sf, &mut cat);
    sf.commit_catalog(&cat, CompressionProfile::Balanced).unwrap();
}

fn cli(args: &[&str], path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_squishdb")).arg("check").arg(path).args(args).output().unwrap()
}

#[test]
fn clean_databases_pass_unmodified() {
    let d = dir("clean");
    let empty = d.join("empty.sqdb");
    drop(open(&empty));
    let r = assert_clean(&empty);
    assert_eq!((r.checked.tables, r.generation), (0, Some(1)));
    assert_eq!(r.superblock_slots, ["unused", "active"]);

    let path = d.join("db.sqdb");
    let mut db = build(&path);
    let backup = d.join("restored.sqdb");
    db.backup_to(&backup).unwrap();
    db.execute("INSERT INTO a (id, k) VALUES (900, 'wal only'); DELETE FROM a WHERE id = 3;").unwrap();
    std::mem::forget(db); // Leaves the WAL behind, as a crash does.
    let crashed = d.join("crashed.sqdb");
    std::fs::copy(&path, &crashed).unwrap();
    std::fs::copy(wal_of(&path), wal_of(&crashed)).unwrap();
    let r = assert_clean(&crashed);
    assert_eq!((r.wal, r.wal_live_frames), ("live", 2));
    assert_eq!((r.checked.tables, r.checked.indexes), (2, 3));
    assert!(r.checked.deleted_slots > 0 && r.checked.column_chunks > 0);

    let r = assert_clean(&backup);
    assert_eq!(r.wal, "absent");

    let mut db = open(&crashed);
    db.execute("ALTER TABLE a DROP COLUMN rare; ALTER TABLE a RENAME COLUMN k TO key2;").unwrap();
    db.checkpoint().unwrap();
    assert_clean_open(db, &crashed);
    let mut db = open(&crashed);
    db.vacuum().unwrap();
    assert_clean_open(db, &crashed);
}

fn assert_clean_open(db: Database, path: &Path) {
    drop(db);
    assert_clean(path);
}

#[test]
fn supported_legacy_format_passes_without_an_upgrade() {
    let path = dir("v4").join("db.sqdb");
    let mut db = open(&path);
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT); CREATE INDEX ik ON t USING HASH (k);")
        .unwrap();
    for i in 0..100 {
        db.execute(&format!("INSERT INTO t VALUES ({}, 'k{}');", i, i % 13)).unwrap();
    }
    db.checkpoint().unwrap();
    db.write_v4_snapshot_for_test().unwrap();
    std::mem::forget(db);
    let copy = path.with_file_name("copy.sqdb");
    std::fs::copy(&path, &copy).unwrap();
    let r = assert_clean(&copy);
    assert_eq!((r.format_version, r.checked.indexes_matched), (Some(4), 1));
}

#[test]
fn wal_written_by_v04_passes() {
    let path = dir("v04-wal").join("db.sqdb");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/format/v0.4.0-alpha.1-wal.sqdb");
    std::fs::copy(&fixture, &path).unwrap();
    std::fs::copy(wal_of(&fixture), wal_of(&path)).unwrap();
    let r = assert_clean(&path);
    assert_eq!((r.format_version, r.wal), (Some(4), "live"));
    assert!(r.wal_live_frames > 0);
}

#[test]
fn damaged_unqueried_column_is_found_in_full_mode() {
    let path = built("column");
    let (mut sf, cat) = StorageFile::open_readonly(&path).unwrap();
    let page = cat.tables[0].pages[1].clone();
    let (base, header) = sf.read_pax_header(&page).unwrap();
    flip(&path, base + header.col_chunks[4].rel_offset as u64);

    // Queries that skip the column still work, and the structural mode says what it skipped.
    assert!(Database::open_readonly(&path).unwrap().execute("SELECT k, SUM(n) FROM a GROUP BY k;").is_ok());
    let r = check_database(&path, false).unwrap();
    assert_eq!(r.outcome(), CheckOutcome::StructureOk);
    assert!(r.skipped.iter().any(|s| s.object == "column chunks"), "{}", r);

    let r = full(&path);
    assert_eq!(r.problems.len(), 1, "{}", r);
    let object = format!("table 'a' page {} column 'rare'", page.page_id);
    assert_problem(&r, &object, "CRC32 mismatch");
    assert!(!r.skipped.is_empty());
    // The other columns are intact, so the indexes can still be compared.
    assert_eq!(r.checked.indexes_matched, 3);

    let out = cli(&["--full", "--json"], &path);
    assert_eq!(out.status.code(), Some(2));
    let json = String::from_utf8(out.stdout).unwrap();
    assert!(json.starts_with("{\"result\":\"corrupt\",\"mode\":\"full\""), "{}", json);
    assert!(json.contains(&object), "{}", json);
}

#[test]
fn damaged_rowids_and_page_headers_are_named() {
    let path = built("header");
    let (mut sf, cat) = StorageFile::open_readonly(&path).unwrap();
    let pages = cat.tables[0].pages.clone();
    let (base, _) = sf.read_pax_header(&pages[0]).unwrap();
    flip(&path, base);
    flip(&path, pages[1].offset + 9);
    let r = check_database(&path, false).unwrap();
    assert_eq!(r.problems.len(), 1, "{}", r);
    assert_problem(&r, &format!("page {}", pages[1].page_id), "header CRC32");
    let r = full(&path);
    assert_problem(&r, &format!("page {} rowids", pages[0].page_id), "CRC32");
    assert!(r.skipped.iter().any(|s| s.object.contains("comparison with live rows")));
    assert_eq!(r.checked.indexes_matched, 0);
}

#[test]
fn damaged_index_block_is_found_in_full_mode() {
    for index in ["a_nk", "a_hash"] {
        let path = built(index);
        let (_, cat) = StorageFile::open_readonly(&path).unwrap();
        let ix = cat.indexes.iter().find(|i| i.name == index).unwrap();
        let offset = ix.blocks.first().map(|b| b.offset);
        flip(&path, offset.unwrap_or_else(|| ix.btree_blocks[0].offset));
        assert_eq!(check_database(&path, false).unwrap().outcome(), CheckOutcome::StructureOk);
        let r = full(&path);
        assert_problem(&r, &format!("index '{}' block 0", index), "CRC32 mismatch");
        assert_eq!(cli(&["--full"], &path).status.code(), Some(2));
    }
}

#[test]
fn invalid_catalog_is_corrupt_even_when_the_older_one_opens() {
    let path = built("catalog");
    let (sf, _) = StorageFile::open_readonly(&path).unwrap();
    let (gen, offset) = (sf.superblock.generation, sf.superblock.catalog_offset);
    flip(&path, offset);
    assert!(Database::open_readonly(&path).is_ok());
    let r = full(&path);
    assert_problem(&r, "catalog of superblock", "CRC32 mismatch");
    assert_eq!((r.catalog, r.generation), ("fallback", Some(gen - 1)));
    assert_eq!(cli(&["--full"], &path).status.code(), Some(2));

    // VACUUM points both slots at one catalog.
    let path = built("catalog_both");
    let mut db = open(&path);
    db.vacuum().unwrap();
    drop(db);
    let (sf, _) = StorageFile::open_readonly(&path).unwrap();
    flip(&path, sf.superblock.catalog_offset);
    let r = full(&path);
    assert_problem(&r, "catalog of superblock A", "CRC32 mismatch");
    assert_eq!((r.catalog, r.generation), ("unreadable", None));
    assert!(!r.skipped.is_empty());
}

#[test]
fn damaged_superblock_slots() {
    let path = built("slots");
    let clean = std::fs::read(&path).unwrap();
    let r = full(&path);
    let newest = if r.superblock == Some('A') { 0 } else { 512 };

    // The older slot is damaged. The newest commit is intact.
    flip(&path, (512 - newest) + 100);
    let r = full(&path);
    assert_eq!(r.outcome(), CheckOutcome::Verified, "{}", r);
    assert!(r.notes.iter().any(|n| n.object.starts_with("superblock")), "{}", r);

    // The newest slot is damaged and nothing can replay that commit.
    std::fs::write(&path, &clean).unwrap();
    flip(&path, newest + 100);
    assert_problem(&full(&path), "superblock", "a newer checkpoint may be lost");
    // A zeroed slot is only normal before the second commit.
    let mut zeroed = clean.clone();
    zeroed[newest as usize..newest as usize + 512].fill(0);
    std::fs::write(&path, &zeroed).unwrap();
    assert_problem(&full(&path), "superblock", "a newer checkpoint may be lost");

    // Both slots are damaged, or the file is no database.
    std::fs::write(&path, &clean).unwrap();
    flip(&path, 100);
    flip(&path, 612);
    assert_problem(&full(&path), "superblocks", "neither slot");
    for len in [0, 700] {
        std::fs::write(&path, &clean[..len]).unwrap();
        assert_problem(&full(&path), "file", "shorter than");
    }
    std::fs::write(&path, &clean[..clean.len() - 1]).unwrap();
    assert_problem(&full(&path), "superblock", "truncated");
}

#[test]
fn torn_checkpoint_with_its_wal_is_recoverable() {
    let path = dir("torn").join("db.sqdb");
    let mut db = build(&path);
    db.execute("INSERT INTO a (id, k) VALUES (901, 'x');").unwrap();
    let wal = std::fs::read(wal_of(&path)).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let r = full(&path);
    // The crash hit while the new superblock was being written, before the WAL was cut.
    flip(&path, if r.superblock == Some('A') { 100 } else { 612 });
    std::fs::write(wal_of(&path), &wal).unwrap();
    let r = assert_clean(&path);
    assert_eq!(r.wal, "live");
    assert!(r.notes.iter().any(|n| n.object.starts_with("superblock")), "{}", r);
}

#[test]
fn wal_states() {
    let path = dir("wal").join("db.sqdb");
    let mut db = build(&path);
    for i in 0..3 {
        db.execute(&format!("INSERT INTO a (id, k) VALUES ({}, 'w');", 910 + i)).unwrap();
    }
    let wal = std::fs::read(wal_of(&path)).unwrap();
    let copy = path.with_file_name("copy.sqdb");
    std::fs::copy(&path, &copy).unwrap();
    let with_wal = |bytes: &[u8]| std::fs::write(wal_of(&copy), bytes).unwrap();
    let frame = wal.len() / 3;

    with_wal(&wal[..wal.len() - 5]);
    let r = assert_clean(&copy);
    assert_eq!((r.wal, r.wal_live_frames), ("recoverable_tail", 2));
    assert_eq!(r.wal_discarded_tail_bytes, frame as u64 - 5);

    // Space that the file system reserved but the crash left unwritten.
    with_wal(&[&wal[..], &[0; 64]].concat());
    assert_eq!(assert_clean(&copy).wal, "recoverable_tail");

    // A damaged length field in the middle looks like an unfinished frame.
    let mut bad = wal.clone();
    bad[frame + 14] ^= 1;
    with_wal(&bad);
    assert_problem(&full(&copy), &format!("WAL byte {}", frame), "before a committed frame");
    let mut bad = wal.clone();
    *bad.last_mut().unwrap() ^= 1;
    with_wal(&bad);
    assert_problem(&full(&copy), "WAL byte", "CRC32");
    assert_eq!(cli(&[], &copy).status.code(), Some(2));

    db.checkpoint().unwrap();
    std::fs::copy(&path, &copy).unwrap();
    with_wal(&wal);
    let r = assert_clean(&copy);
    assert_eq!((r.wal, r.wal_stale_frames, r.wal_live_frames), ("stale", 3, 0));

    // A WAL from a newer database does not belong to this file.
    db.execute("INSERT INTO a (id) VALUES (950);").unwrap();
    db.checkpoint().unwrap();
    db.execute("INSERT INTO a (id) VALUES (951);").unwrap();
    std::fs::copy(wal_of(&path), wal_of(&copy)).unwrap();
    assert_problem(&full(&copy), "WAL byte 0", "exceeds database generation");
}

#[test]
fn wrong_content_with_valid_checksums_is_found() {
    let table = |cat: &Catalog| cat.tables.iter().position(|t| t.schema.name == "a").unwrap();
    let index = |cat: &Catalog, n: &str| cat.indexes.iter().position(|i| i.name == n).unwrap();

    let path = built("missing_entry");
    edit_catalog(&path, |sf, cat| {
        let i = index(cat, "a_nk");
        let mut entries = sf.read_btree_index_block(&cat.indexes[i].btree_blocks[0]).unwrap();
        let live = entries
            .iter()
            .position(|e| {
                let pages = &cat.tables[table(cat)].pages;
                pages.iter().any(|p| p.page_id == e.1 && !p.is_deleted(e.2))
            })
            .unwrap();
        entries.remove(live);
        cat.indexes[i].btree_blocks[0] =
            sf.write_btree_index_block(&entries, 2, CompressionProfile::Balanced).unwrap();
    });
    let r = full(&path);
    assert_problem(&r, "index 'a_nk'", "do not match its live rows");
    assert_eq!(r.checked.indexes_matched, 2);

    // Same number of entries, one wrong key.
    let path = built("wrong_key");
    edit_catalog(&path, |sf, cat| {
        let i = index(cat, "a_extra");
        let mut entries = sf.read_btree_index_block(&cat.indexes[i].btree_blocks[0]).unwrap();
        let last = entries.len() - 1;
        entries[last].0[1] = Value::Real(1e9);
        cat.indexes[i].btree_blocks[0] =
            sf.write_btree_index_block(&entries, 2, CompressionProfile::Balanced).unwrap();
    });
    assert_problem(&full(&path), "index 'a_extra'", "do not match its live rows");

    let path = built("dangling");
    edit_catalog(&path, |sf, cat| {
        let i = index(cat, "a_hash");
        let mut entries = sf.read_index_block(&cat.indexes[i].blocks[0]).unwrap();
        entries[0].1 = 0;
        cat.indexes[i].blocks[0] =
            sf.write_index_block(&entries, CompressionProfile::Balanced).unwrap();
    });
    assert_problem(&full(&path), "index 'a_hash' block 0", "page 0 slot");

    let path = built("zone");
    edit_catalog(&path, |_, cat| {
        let t = table(cat);
        cat.tables[t].pages[0].zone_maps[2].max_val = Some(Value::Real(-1.0));
    });
    let r = full(&path);
    assert_problem(&r, "column 'v'", "zone map");
    assert!(!r.to_string().contains("-1"), "a finding must not print values: {}", r);

    // The structural mode already sees damage in the catalog itself.
    let path = built("structure");
    edit_catalog(&path, |_, cat| {
        let t = table(cat);
        let rows = cat.tables[t].pages[0].row_count;
        cat.tables[t].pages[0].deleted_slots.push(rows);
        cat.tables[t].pages[1].offset = cat.tables[t].pages[2].offset;
        cat.tables[t].pages[3].offset = 1 << 40;
        let i = index(cat, "a_hash");
        cat.indexes[i].columns[0] = "gone".into();
    });
    let r = check_database(&path, false).unwrap();
    assert_problem(&r, "table 'a' page", "deleted slot");
    assert_problem(&r, "table 'a' page", "overlaps");
    assert_problem(&r, "table 'a' page", "outside the data area");
    assert_problem(&r, "index 'a_hash'", "does not exist");
}

/// Opening a file does not compare the deleted slots with the rows of the page, so queries must not
/// rely on it.
#[test]
fn queries_ignore_deleted_slots_after_the_last_row() {
    let path = built("late_slots");
    let queries = |path: &Path| {
        let mut db = open(path);
        [
            "SELECT SUM(n), MAX(v) FROM a",
            "SELECT n, SUM(v) FROM a WHERE n > 100 GROUP BY n ORDER BY n",
            "SELECT SUM(n + 1), COUNT(DISTINCT k) FROM a",
            "SELECT k, SUM(n * 2) FROM a WHERE v > n GROUP BY k ORDER BY k",
            "SELECT id, v FROM a WHERE k <> 'k3' ORDER BY v DESC LIMIT 5",
            "SELECT x.id, SUM(y.n) FROM a AS x JOIN a AS y ON x.id = y.id GROUP BY x.id ORDER BY x.id",
            "SELECT * FROM a WHERE n + 1 > 5 ORDER BY id",
        ]
        .map(|sql| format!("{:?}", db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().map(|r| match r {
            QueryResult::Rows { rows, .. } => rows,
            other => panic!("{sql}: {other:?}"),
        })))
    };
    let want = queries(&path);
    edit_catalog(&path, |_, cat| {
        let t = cat.tables.iter().position(|t| t.schema.name == "a").unwrap();
        for page in cat.tables[t].pages.iter_mut() {
            let rows = page.row_count;
            page.deleted_slots.extend([rows, rows + 1, u32::MAX]);
        }
    });
    assert_problem(&check_database(&path, false).unwrap(), "table 'a' page", "deleted slot");
    assert_eq!(queries(&path), want);
}

#[test]
fn a_concurrent_writer_does_not_cause_false_findings() {
    let path = dir("concurrent").join("db.sqdb");
    let opts = DbOptions { page_rows: 32, ..DbOptions::default() };
    let db = SharedDatabase::open_with_options(&path, opts).unwrap();
    db.connect()
        .execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT); CREATE INDEX ik ON t (k);")
        .unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut i = 0;
            while !done.load(Ordering::Relaxed) {
                let mut c = db.connect();
                c.execute(&format!("INSERT INTO t VALUES ({}, 'k{}');", i, i % 5)).unwrap();
                c.execute(&format!("DELETE FROM t WHERE id = {};", i - 7)).unwrap();
                if i % 4 == 0 {
                    db.checkpoint().unwrap();
                }
                i += 1;
            }
        });
        let results: Vec<_> = (0..100).map(|_| check_database(&path, true)).collect();
        done.store(true, Ordering::Relaxed);
        let mut verified = 0;
        for r in results {
            match r {
                Ok(r) => {
                    assert_eq!(r.outcome(), CheckOutcome::Verified, "{}", r);
                    verified += 1;
                }
                Err(e) => assert!(matches!(e, Error::Busy(_)), "{}", e),
            }
        }
        assert!(verified > 0);
    });
}

#[test]
fn command_line_exit_codes() {
    let path = built("cli");
    let out = cli(&[], &path);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.starts_with("Result: structure ok") && text.contains("not read"), "{}", text);
    let out = cli(&["--full", "--json"], &path);
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("\"result\":\"verified\"") && text.contains("\"skipped\":[]"), "{}", text);

    // Code 1 means that no check ran.
    assert_eq!(cli(&["--repair"], &path).status.code(), Some(1));
    let missing = path.with_file_name("missing.sqdb");
    assert_eq!(cli(&[], &missing).status.code(), Some(1));
    assert!(!path.with_file_name("missing.sqdb.lock").exists());
    let _writer = open(&path);
    assert_eq!(cli(&[], &path).status.code(), Some(1));
}
