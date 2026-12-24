//! `analyze_database` and `squishdb analyze`: totals, labels, and no writes.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};

use squishdb::pax::CompressionProfile;
use squishdb::storage::StorageFile;
use squishdb::types::Error;
use squishdb::{
    analyze_database, AnalyzeReport, ColumnCost, Database, DbOptions, LogicalBytes, SharedDatabase,
    TableCost,
};

fn dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("squishdb_analyze_{}_{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn wal_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_os_string();
    s.push("-wal");
    PathBuf::from(s)
}

fn open_with(path: &Path, compression: CompressionProfile) -> Database {
    let opts = DbOptions {
        page_rows: 100,
        compression,
        auto_checkpoint_rows: 1_000_000,
        ..DbOptions::default()
    };
    Database::open_with_options(path, opts).unwrap()
}

fn open(path: &Path) -> Database {
    open_with(path, CompressionProfile::Balanced)
}

/// 500 rows in 5 pages, then a second checkpoint with an added column, deletes, and 100 more rows.
/// `note` has `i % 7` bytes in row `i`, and every tenth `price` is NULL.
fn build(path: &Path) -> Database {
    let mut db = open(path);
    db.execute(
        "CREATE TABLE ticks (id INTEGER PRIMARY KEY, sym TEXT, price REAL, note TEXT);
         CREATE TABLE empty_table (x TEXT, y INTEGER);
         CREATE INDEX t_sym ON ticks (sym);
         CREATE INDEX t_hash ON ticks USING HASH (price);",
    )
    .unwrap();
    insert(&mut db, 0..500, "");
    db.checkpoint().unwrap();
    db.execute("ALTER TABLE ticks ADD COLUMN venue INTEGER DEFAULT 9; DELETE FROM ticks WHERE id < 20;")
        .unwrap();
    insert(&mut db, 500..600, ", 4");
    db.checkpoint().unwrap();
    db
}

fn insert(db: &mut Database, ids: std::ops::Range<usize>, extra: &str) {
    let rows: Vec<String> = ids
        .map(|i| {
            let price = if i % 10 == 0 { "NULL".into() } else { format!("{}.5", i * 37 % 1000) };
            format!("({}, 'S{}', {}, '{}'{})", i, i % 3, price, "x".repeat(i % 7), extra)
        })
        .collect();
    db.execute(&format!("INSERT INTO ticks VALUES {};", rows.join(","))).unwrap();
}

/// A copy of a database that still has a live WAL, as after a crash.
fn crashed_copy(db: Database, path: &Path) -> PathBuf {
    std::mem::forget(db);
    let copy = path.with_file_name("crashed.sqdb");
    std::fs::copy(path, &copy).unwrap();
    std::fs::copy(wal_of(path), wal_of(&copy)).unwrap();
    copy
}

fn pages(n: usize) -> Option<NonZeroUsize> {
    NonZeroUsize::new(n)
}

/// Analyzes with and without a sample. Asserts that all totals add up and no file changed.
fn analyze(path: &Path, sample: Option<NonZeroUsize>) -> AnalyzeReport {
    let files = || (std::fs::read(path).unwrap(), std::fs::read(wal_of(path)).ok());
    let before = files();
    let r = analyze_database(path, None, sample).unwrap();
    assert!(files() == before, "analyze changed the database files");
    assert_eq!(r.file_bytes, before.0.len() as u64);
    assert_eq!(r.wal_bytes, before.1.map_or(0, |w| w.len() as u64));
    assert_reconciles(&r);
    r
}

fn assert_reconciles(r: &AnalyzeReport) {
    let parts = r.superblock_bytes
        + r.catalog_bytes
        + r.table_page_bytes
        + r.index_bytes
        + r.free_bytes
        + r.tail_bytes;
    assert_eq!(parts as i64 + r.unattributed_bytes, r.file_bytes as i64);
    for t in &r.tables {
        let columns: u64 = t.columns.iter().filter_map(|c| c.stored_bytes).sum();
        assert_eq!(
            t.page_bytes,
            t.header_bytes
                + t.rowids.stored_bytes.unwrap_or(0)
                + columns
                + t.unreadable_bytes
                + t.unattributed_bytes
        );
    }
}

fn table<'a>(r: &'a AnalyzeReport, name: &str) -> &'a TableCost {
    r.tables.iter().find(|t| t.name == name).unwrap()
}

fn column<'a>(t: &'a TableCost, name: &str) -> &'a ColumnCost {
    t.columns.iter().find(|c| c.name == name).unwrap()
}

fn cli(path: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_squishdb")).arg("analyze").arg(path).args(args).output().unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn totals_match_the_file_and_stats() {
    let path = dir("totals").join("db.sqdb");
    drop(build(&path));
    let r = analyze(&path, None);
    assert_eq!((r.result(), r.unattributed_bytes, r.tail_bytes), ("complete", 0, 0));
    // The first checkpoint left its catalog and index blocks behind.
    assert!(r.free_bytes > 0);

    let stats = Database::open_readonly(&path).unwrap().stats().unwrap();
    assert_eq!(r.file_bytes, stats.db_file_bytes);
    assert_eq!(r.catalog_bytes, stats.catalog_stored_bytes);
    assert_eq!(r.catalog_encoded_bytes, stats.catalog_raw_bytes);
    assert_eq!(r.index_bytes, stats.index_disk_bytes);
    assert_eq!(r.generation, stats.generation);
    for (t, s) in r.tables.iter().zip(&stats.tables) {
        assert_eq!((t.page_bytes, t.pages), (s.stored_pax_bytes, s.page_count as u64));
        assert_eq!((t.live_rows, t.deleted_slots), (s.live_rows, s.deleted_slots));
        let encoded: u64 =
            t.columns.iter().chain([&t.rowids]).map(|c| c.encoded_bytes.unwrap()).sum();
        assert_eq!(encoded, s.raw_pax_bytes);
        assert_eq!(t.unattributed_bytes, 0);
    }

    let t = table(&r, "ticks");
    assert_eq!((t.live_rows, t.deleted_slots, t.pages), (580, 20, 6));
    assert_eq!(t.indexes.iter().map(|i| i.stored_bytes).sum::<u64>(), r.index_bytes);
    assert_eq!((t.indexes[0].entries, t.indexes[0].buffered_entries), (600, 0));

    let mut db = open(&path);
    db.vacuum().unwrap();
    drop(db);
    let r = analyze(&path, None);
    assert_eq!((r.free_bytes, r.unattributed_bytes), (0, 0));
}

#[test]
fn aliases_added_columns_and_empty_tables_are_labeled() {
    let path = dir("labels").join("db.sqdb");
    drop(build(&path));
    let r = analyze(&path, None);
    let t = table(&r, "ticks");
    assert_eq!(t.rowids.logical, LogicalBytes::Exact(600 * 8));
    let id = column(t, "id");
    assert_eq!((id.logical, id.stored_bytes, id.chunks), (LogicalBytes::InRowids, Some(0), 0));
    let venue = column(t, "venue");
    assert_eq!((venue.chunks, venue.pages_without_column), (1, 5));
    assert_eq!(venue.logical, LogicalBytes::Exact(100 * 8));
    assert_eq!(column(t, "price").logical, LogicalBytes::Exact(540 * 8));
    // Page headers do not record text lengths.
    assert_eq!(column(t, "note").logical, LogicalBytes::Unknown);
    assert_eq!((t.sampled_pages, column(t, "note").codecs.is_none()), (None, true));

    let e = table(&r, "empty_table");
    assert_eq!((e.live_rows, e.pages, e.page_bytes), (0, 0, 0));
    assert_eq!(column(e, "x").logical, LogicalBytes::Exact(0));

    let fresh = path.with_file_name("fresh.sqdb");
    drop(open(&fresh));
    let r = analyze(&fresh, pages(3));
    assert_eq!((r.tables.len(), r.unattributed_bytes), (0, 0));
}

#[test]
fn sample_finds_codecs_and_labels_estimates() {
    let path = dir("sample").join("db.sqdb");
    drop(build(&path));
    let note_bytes: u64 = (0..600).map(|i| i % 7).sum();

    // More pages than the table has: every chunk is decoded, so the figures are exact.
    let r = analyze(&path, pages(1000));
    let t = table(&r, "ticks");
    assert_eq!(t.sampled_pages, Some(6));
    assert_eq!(column(t, "note").logical, LogicalBytes::Exact(note_bytes));
    assert_eq!(column(t, "sym").logical, LogicalBytes::Exact(1200));
    for c in t.columns.iter().chain([&t.rowids]) {
        let codecs = c.codecs.as_ref().unwrap();
        assert_eq!(codecs.iter().map(|u| u.chunks).sum::<u64>(), c.chunks, "{}", c.name);
        assert_eq!(codecs.iter().map(|u| u.encoded_bytes).sum::<u64>(), c.encoded_bytes.unwrap());
        assert_eq!(codecs.iter().map(|u| u.stored_bytes).sum::<u64>(), c.stored_bytes.unwrap());
    }
    let codec = |t: &TableCost, c: &str| {
        let u = &column(t, c).codecs.as_ref().unwrap()[0];
        (u.id, u.name)
    };
    assert_eq!(codec(t, "sym"), (Some(1), "dictionary_front_coded"));
    assert_eq!(codec(t, "price"), (Some(1), "scaled_decimal"));
    assert_eq!(codec(t, "venue"), (Some(0), "constant"));

    let r = analyze(&path, pages(2));
    let t = table(&r, "ticks");
    assert_eq!((t.sampled_pages, t.pages), (Some(2), 6));
    let LogicalBytes::Estimated(n) = column(t, "note").logical else {
        panic!("{:?}", column(t, "note").logical)
    };
    assert!(n.abs_diff(note_bytes) < note_bytes / 20, "{} vs {}", n, note_bytes);
    assert_eq!(column(t, "price").logical, LogicalBytes::Exact(540 * 8));
}

#[test]
fn every_codec_is_named() {
    let path = dir("codecs").join("db.sqdb");
    // `None` also shows that a codec is found when there is no secondary compression.
    let mut db = open_with(&path, CompressionProfile::None);
    db.execute("CREATE TABLE c (seq INTEGER, same INTEGER, runs INTEGER, noise REAL, nul TEXT, uniq BLOB);")
        .unwrap();
    let rows: Vec<String> = (0..100u64)
        .map(|i| {
            let h = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let noise = (h >> 12) as f64 / 7e9;
            format!("({}, 5, {}, {:?}, NULL, X'{:016x}')", i * 3, i / 34 * 1_000_000, noise, h)
        })
        .collect();
    db.execute(&format!("INSERT INTO c VALUES {};", rows.join(","))).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    let r = analyze(&path, pages(1));
    let t = table(&r, "c");
    for (name, id, codec) in [
        ("seq", Some(2), "delta_bitpack"),
        ("same", Some(0), "constant"),
        ("runs", Some(4), "rle"),
        ("noise", Some(2), "byte_shuffle"),
        ("nul", None, "all_null"),
        ("uniq", Some(2), "raw_split"),
    ] {
        let c = column(t, name);
        let u = &c.codecs.as_ref().unwrap()[0];
        assert_eq!((u.id, u.name), (id, codec), "{}", name);
        assert_eq!(c.compression, [1, 0, 0]);
        assert_eq!(c.encoded_bytes, c.stored_bytes);
    }
    assert_eq!(column(t, "nul").logical, LogicalBytes::Exact(0));
    assert_eq!(column(t, "uniq").logical, LogicalBytes::Exact(800));
}

#[test]
fn wal_rows_are_buffered_and_nothing_is_checkpointed() {
    let path = dir("wal").join("db.sqdb");
    let mut db = build(&path);
    let generation = db.stats().unwrap().generation;
    insert(&mut db, 600..610, ", 1");
    db.execute("DELETE FROM ticks WHERE id = 300; CREATE INDEX t_venue ON ticks (venue);").unwrap();
    let copy = crashed_copy(db, &path);

    let r = analyze(&copy, pages(1));
    let t = table(&r, "ticks");
    assert_eq!((r.generation, r.wal_unread_bytes), (generation, 0));
    assert_eq!((t.live_rows, t.buffered_rows, t.deleted_slots), (589, 10, 21));
    let ix = t.indexes.iter().find(|i| i.name == "t_venue").unwrap();
    assert_eq!((ix.blocks, ix.stored_bytes), (0, 0));
    assert!(ix.buffered_entries > 0);

    // A torn last frame is reported, because its rows are in no count.
    let mut wal = std::fs::read(wal_of(&copy)).unwrap();
    wal.extend_from_slice(b"SQWL torn");
    std::fs::write(wal_of(&copy), wal).unwrap();
    assert_eq!(analyze(&copy, None).wal_unread_bytes, 9);

    // Pages of a table that the WAL drops are free space, not a residual.
    let mut db = open(&copy);
    db.checkpoint().unwrap();
    db.execute("DROP TABLE ticks;").unwrap();
    let dir = copy.with_file_name("dropped");
    std::fs::create_dir_all(&dir).unwrap();
    let dropped = dir.join("db.sqdb");
    std::fs::copy(&copy, &dropped).unwrap();
    std::fs::copy(wal_of(&copy), wal_of(&dropped)).unwrap();
    let r = analyze(&dropped, None);
    assert_eq!((r.tables.len(), r.table_page_bytes, r.unattributed_bytes), (1, 0, 0));
}

#[test]
fn older_format_is_not_migrated() {
    let path = dir("v4").join("db.sqdb");
    let mut db = build(&path);
    db.write_v4_snapshot_for_test().unwrap();
    let copy = crashed_copy(db, &path);
    let r = analyze(&copy, pages(2));
    assert_eq!((r.format_version, r.result(), r.unattributed_bytes), (4, "complete", 0));
    assert_eq!(table(&r, "ticks").indexes.len(), 2);
    assert_eq!(analyze(&copy, None).format_version, 4);
}

fn flip(path: &Path, offset: u64) {
    let mut b = std::fs::read(path).unwrap();
    b[offset as usize] ^= 0x10;
    std::fs::write(path, b).unwrap();
}

#[test]
fn damage_is_reported_and_never_shown_as_zero() {
    let path = dir("damage").join("db.sqdb");
    drop(build(&path));
    let clean = std::fs::read(&path).unwrap();
    let (mut sf, cat) = StorageFile::open_readonly(&path).unwrap();
    let ticks = cat.tables.iter().find(|t| t.schema.name == "ticks").unwrap();
    let p = &ticks.pages[0];
    let (base, header) = sf.read_pax_header(p).unwrap();
    let end = sf.superblock.data_end_offset;

    // A damaged chunk only shows up when the sample decodes it.
    flip(&path, base + header.col_chunks[3].rel_offset as u64);
    assert_eq!(analyze(&path, None).result(), "complete");
    let r = analyze(&path, pages(6));
    assert_eq!(r.problems.len(), 1);
    assert_eq!(r.problems[0].object, format!("table 'ticks' page {} column 'note'", p.page_id));
    assert!(matches!(column(table(&r, "ticks"), "note").logical, LogicalBytes::Estimated(_)));

    std::fs::write(&path, &clean).unwrap();
    flip(&path, p.offset + 9);
    let r = analyze(&path, pages(6));
    let t = table(&r, "ticks");
    assert_eq!((t.unreadable_pages, t.unreadable_bytes), (1, p.stored_len as u64));
    assert_eq!((t.column_figures(), t.sampled_pages, r.result()), ("partial", Some(5), "corrupt"));

    for q in &ticks.pages[1..] {
        flip(&path, q.offset + 9);
    }
    let r = analyze(&path, None);
    let price = column(table(&r, "ticks"), "price");
    assert_eq!((price.logical, price.stored_bytes), (LogicalBytes::Unknown, None));
    let out = cli(&path, &["--json"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stdout(&out).contains(
        "{\"name\":\"price\",\"type\":\"REAL\",\"logical_bytes\":null,\"logical_basis\":\"unknown\",\"encoded_bytes\":null,\"stored_bytes\":null"
    ));
    let out = cli(&path, &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stdout(&out).contains("PARTIAL") && stdout(&out).contains("\nProblem: table 'ticks'"));

    // Bytes after the last checkpoint have their own line.
    let mut tail = clean.clone();
    tail.extend_from_slice(&[7; 123]);
    std::fs::write(&path, &tail).unwrap();
    let r = analyze(&path, None);
    assert_eq!((r.tail_bytes, r.result()), (123, "complete"));

    // The older generation still opens, but its figures would not describe this file.
    std::fs::write(&path, &clean).unwrap();
    flip(&path, end - 1);
    assert!(Database::open_readonly(&path).is_ok());
    assert!(matches!(analyze_database(&path, None, None), Err(Error::Corruption(_))));
}

/// Numbers after `label` on the first line that starts with it.
fn numbers(text: &str, label: &str) -> Vec<String> {
    let line = text
        .lines()
        .find_map(|l| l.trim_start().strip_prefix(label))
        .unwrap_or_else(|| panic!("no '{}' in:\n{}", label, text));
    line.split_whitespace().map(str::to_string).collect()
}

#[test]
fn text_and_json_agree() {
    let path = dir("cli").join("db.sqdb");
    drop(build(&path));
    let r = analyze(&path, pages(2));
    let args = ["--table", "TICKS", "--sample", "2"];
    let (text, json) = (cli(&path, &args), cli(&path, &[&args[..], &["--json"]].concat()));
    assert_eq!((text.status.code(), json.status.code()), (Some(0), Some(0)));
    let (text, json) = (stdout(&text), stdout(&json));
    assert!(json.starts_with("{\"analyze_version\":1,\"result\":\"complete\",\"format_version\":5,"));
    assert!(!json.contains("empty_table") && !text.contains("empty_table"));

    for (label, key, n) in [
        ("superblocks", "superblock_bytes", r.superblock_bytes),
        ("catalog", "catalog_bytes", r.catalog_bytes),
        ("table pages", "table_page_bytes", r.table_page_bytes),
        ("index blocks", "index_bytes", r.index_bytes),
        ("free until VACUUM", "free_bytes", r.free_bytes),
        ("after last checkpoint", "tail_bytes", r.tail_bytes),
        ("total page bytes", "page_bytes", table(&r, "ticks").page_bytes),
        ("page headers", "header_bytes", table(&r, "ticks").header_bytes),
    ] {
        assert_eq!(numbers(&text, label), [n.to_string()], "{}", label);
        assert!(json.contains(&format!("\"{}\":{}", key, n)), "{}", key);
    }
    for c in &table(&r, "ticks").columns {
        let (encoded, stored) = (c.encoded_bytes.unwrap(), c.stored_bytes.unwrap());
        let row = numbers(&text, &format!("{} {}", c.name, c.col_type.as_str()));
        assert_eq!(row[..3], [c.logical.to_string(), encoded.to_string(), stored.to_string()]);
        let logical = c.logical.bytes().map_or("null".into(), |n| n.to_string());
        let want = format!(
            "{{\"name\":\"{}\",\"type\":\"{}\",\"logical_bytes\":{},\"logical_basis\":\"{}\",\"encoded_bytes\":{},\"stored_bytes\":{},",
            c.name, c.col_type.as_str(), logical, c.logical.basis(), encoded, stored
        );
        assert!(json.contains(&want), "{} not in {}", want, json);
        for u in c.codecs.iter().flatten() {
            let id = u.id.unwrap();
            assert!(text.contains(&format!("codec {}={} {}", id, u.name, u.chunks)));
            assert!(json.contains(&format!("{{\"id\":{},\"name\":\"{}\",\"chunks\":{},", id, u.name, u.chunks)));
        }
    }
}

#[test]
fn bad_arguments_and_missing_files_exit_with_1() {
    let d = dir("args");
    let path = d.join("db.sqdb");
    drop(build(&path));
    for (args, message) in [
        (&["--table", "nope"][..], "No such table"),
        (&["--table"], "Missing value for --table"),
        (&["--sample", "0"], "Invalid --sample value"),
        (&["--full"], "Unknown analyze option"),
    ] {
        let out = cli(&path, args);
        assert_eq!(out.status.code(), Some(1), "{:?}", args);
        assert!(out.stdout.is_empty());
        assert!(String::from_utf8_lossy(&out.stderr).contains(message), "{:?}", args);
    }
    let missing = d.join("typo.sqdb");
    assert_eq!(cli(&missing, &[]).status.code(), Some(1));
    assert!(std::fs::read_dir(&d).unwrap().all(|e| {
        !e.unwrap().file_name().to_string_lossy().starts_with("typo")
    }));
    let writer = open(&path);
    assert!(matches!(analyze_database(&path, None, None), Err(Error::Busy(_))));
    drop(writer);
}

#[test]
fn reports_stay_consistent_while_a_shared_writer_commits() {
    let path = dir("shared").join("db.sqdb");
    drop(build(&path));
    let shared = SharedDatabase::open(&path).unwrap();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            for i in 0..60 {
                shared
                    .connect()
                    .execute(&format!("INSERT INTO ticks (id, sym) VALUES ({}, 'w');", 1000 + i))
                    .unwrap();
                if i % 10 == 9 {
                    shared.checkpoint().unwrap();
                }
            }
            done.store(true, Ordering::SeqCst);
        });
        let mut last = 580;
        loop {
            let stop = done.load(Ordering::SeqCst);
            match analyze_database(&path, None, pages(1)) {
                Ok(r) => {
                    assert!(r.problems.is_empty(), "{}", r);
                    assert_reconciles(&r);
                    let live = table(&r, "ticks").live_rows;
                    assert!(live >= last, "{} rows after {}", live, last);
                    last = live;
                }
                Err(Error::Busy(_)) => {}
                Err(e) => panic!("{}", e),
            }
            if stop {
                break;
            }
        }
        assert_eq!(last, 640);
    });
}
