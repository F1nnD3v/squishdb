//! Bodies of the libFuzzer targets in `fuzz/fuzz_targets`.
//!
//! They live here so `tests/fuzz_regressions.rs` replays the same code on
//! stable Rust without libFuzzer.

use std::path::PathBuf;

use squishdb::encoding::{decode_column as decode_values, decode_column_vector};
use squishdb::index::{decode_btree_block, decode_index_block};
use squishdb::pax::{decompress_bytes, CompressionAlgo};
use squishdb::storage::Catalog;
use squishdb::types::ColumnType;
use squishdb::{migrate_sqlite, Database, DbOptions, MigrateOptions};

/// One directory per process and thread, reused for every input.
fn work_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sqdb_fuzz_{}_{}_{:?}",
        tag,
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn remove_database(path: &std::path::Path) {
    for suffix in ["", "-wal", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
    }
}

/// Deep nesting overflows the default stack, see `tests/sql_fuzz.rs`.
fn on_large_stack(f: impl FnOnce() + Send) {
    std::thread::scope(|scope| {
        std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(scope, f).unwrap().join().unwrap();
    });
}

pub fn parse_sql(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else { return };
    on_large_stack(|| {
        let _ = squishdb::sql::parse_sql(s);
        let _ = squishdb::sql::parse_expr_str(s);
    });
}

/// Fixed schema with data, then the input runs as SQL against it.
pub fn execute_sql(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else { return };
    if s.to_ascii_uppercase().contains("BACKUP") {
        return;
    }
    let path = work_dir("exec").join("f.sqdb");
    remove_database(&path);
    let mut o = DbOptions::default();
    o.page_rows = 16;
    o.parallel_workers = 1;
    let mut db = Database::open_with_options(&path, o).unwrap();
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b REAL, c TEXT, d BLOB);
         CREATE TABLE u (id INTEGER PRIMARY KEY, t_id INTEGER, x TEXT);
         CREATE INDEX ia ON t (a); CREATE INDEX ic ON t USING HASH (c);
         INSERT INTO t VALUES (1, 10, 1.5, 'a', X'00'), (2, -5, NULL, 'bb', X''), (3, NULL, -0.0, NULL, NULL),
                              (4, 9223372036854775807, 1e308, 'zz', X'ffff'), (5, -9223372036854775808, 0.1, '', X'01');
         INSERT INTO u VALUES (1, 1, 'x'), (2, 2, 'y'), (3, 9, NULL);
         CHECKPOINT;
         INSERT INTO t VALUES (6, 6, 6.0, 'six', X'06');",
    )
    .unwrap();
    on_large_stack(|| {
        let _ = db.execute(s);
    });
}

/// Decoders read page bytes after the CRC check. A crafted file passes any
/// CRC, so the decoders must reject bad input with an error, never a panic.
pub fn decode_column(data: &[u8]) {
    if data.len() < 3 {
        return;
    }
    let Ok(ty) = ColumnType::from_u8(1 + data[0] % 4) else { return };
    let rows = u16::from_le_bytes([data[1], data[2]]) as usize % 8193;
    let buf = &data[3..];
    let _ = decode_values(ty, buf, &mut 0, rows);
    let _ = decode_column_vector(ty, buf, &mut 0, rows);
}

pub fn decode_blocks(data: &[u8]) {
    if data.len() < 5 {
        return;
    }
    let Ok(algo) = CompressionAlgo::from_u8(data[0] % 4) else { return };
    let raw_len = u32::from_le_bytes([data[1], data[2], data[3], data[4]]) % (1 << 24);
    let body = &data[5..];
    let crc = crc32fast::hash(body);
    let _ = decompress_bytes(body, algo, raw_len as usize);
    let _ = decode_index_block(body, algo, raw_len, crc);
    let _ = decode_btree_block(body, algo, raw_len, crc);
}

pub fn catalog(data: &[u8]) {
    let _ = Catalog::deserialize(data);
    let _ = Catalog::deserialize_v4(data);
}

/// Whole-file input: open, then read every table.
pub fn open_file(data: &[u8]) {
    let path = work_dir("open").join("f.sqdb");
    remove_database(&path);
    std::fs::write(&path, data).unwrap();
    if let Ok(mut db) = Database::open_readonly(&path) {
        for t in db.table_names() {
            let _ = db.scan_all(&t);
            let _ = db.execute(&format!("SELECT COUNT(*) FROM {}", t));
        }
    }
}

/// Input is a SQLite 3 file. Migration must fail cleanly on malformed pages.
pub fn sqlite_import(data: &[u8]) {
    let dir = work_dir("sqlite");
    let src = dir.join("in.sqlite");
    let dst = dir.join("out.sqdb");
    remove_database(&src);
    remove_database(&dst);
    std::fs::write(&src, data).unwrap();
    let _ = migrate_sqlite(&src, &dst, MigrateOptions::default());
}
