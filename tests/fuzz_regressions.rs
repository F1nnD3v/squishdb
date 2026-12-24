//! Replays the versioned fuzz inputs on stable Rust.
//!
//! `tests/fuzz_regressions/<target>/` holds minimized inputs that once failed.
//! `fuzz/seeds/<target>/` holds the seeds a fuzz campaign starts from.
//!
//! Replay one input, for example a downloaded artifact:
//!   SQUISHDB_FUZZ_INPUT=open_file:path/to/input \
//!     cargo test --test fuzz_regressions -- --nocapture
//! Rewrite the seeds built here:
//!   cargo test --test fuzz_regressions -- --ignored write_seeds

mod fuzz_targets;

use std::path::{Path, PathBuf};

use squishdb::encoding::encode_column;
use squishdb::index::{encode_btree_block, encode_index_block};
use squishdb::pax::{compress_bytes, CompressionAlgo, CompressionProfile};
use squishdb::storage::{Catalog, StorageFile};
use squishdb::types::{ColumnType, Value};
use squishdb::{Database, DbOptions};

const TARGETS: [(&str, fn(&[u8])); 7] = [
    ("parse_sql", fuzz_targets::parse_sql),
    ("execute_sql", fuzz_targets::execute_sql),
    ("decode_column", fuzz_targets::decode_column),
    ("decode_blocks", fuzz_targets::decode_blocks),
    ("catalog", fuzz_targets::catalog),
    ("open_file", fuzz_targets::open_file),
    ("sqlite_import", fuzz_targets::sqlite_import),
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    out.sort();
    out
}

fn replay(base: &Path) -> usize {
    let mut count = 0;
    for (name, run) in TARGETS {
        for file in files(&base.join(name)) {
            // The test harness prints this line when the input panics.
            println!("replaying {}", file.display());
            run(&std::fs::read(&file).unwrap());
            count += 1;
        }
    }
    count
}

#[test]
fn regression_inputs_do_not_panic() {
    replay(&root().join("tests/fuzz_regressions"));
}

#[test]
fn seed_inputs_do_not_panic() {
    let seeds = root().join("fuzz/seeds");
    // The published crate leaves out `fuzz/`.
    if !seeds.exists() {
        return;
    }
    for (name, _) in TARGETS {
        assert!(!files(&seeds.join(name)).is_empty(), "no seeds for {}", name);
    }
    replay(&seeds);
}

/// A seed the reader rejects gives the fuzzer nothing to mutate.
#[test]
fn file_seeds_are_valid() {
    let seeds = root().join("fuzz/seeds");
    let dir = std::env::temp_dir().join(format!("squishdb_fuzz_seeds_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for file in files(&seeds.join("open_file")) {
        let copy = dir.join("seed.sqdb");
        std::fs::copy(&file, &copy).unwrap();
        let mut db = Database::open_readonly(&copy).unwrap_or_else(|e| panic!("{}: {}", file.display(), e));
        for t in db.table_names() {
            db.scan_all(&t).unwrap();
        }
    }
    for file in files(&seeds.join("sqlite_import")) {
        let dst = dir.join(format!("{}.sqdb", file.file_name().unwrap().to_str().unwrap()));
        squishdb::migrate_sqlite(&file, &dst, Default::default())
            .unwrap_or_else(|e| panic!("{}: {}", file.display(), e));
    }
    for file in files(&seeds.join("catalog")) {
        let bytes = std::fs::read(&file).unwrap();
        Catalog::deserialize(&bytes).or_else(|_| Catalog::deserialize_v4(&bytes)).unwrap();
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn replay_input_from_env() {
    let Ok(spec) = std::env::var("SQUISHDB_FUZZ_INPUT") else { return };
    let (target, file) = spec.split_once(':').expect("use SQUISHDB_FUZZ_INPUT=<target>:<file>");
    let (_, run) = TARGETS.iter().find(|(name, _)| *name == target).expect("unknown target");
    run(&std::fs::read(file).unwrap());
}

fn column_seeds() -> Vec<(String, Vec<u8>)> {
    let int = |f: fn(i64) -> i64| (0..48).map(|i| Value::Integer(f(i))).collect::<Vec<_>>();
    let real = |f: fn(i64) -> f64| (0..48).map(|i| Value::Real(f(i))).collect::<Vec<_>>();
    let text = |f: fn(i64) -> String| (0..48).map(|i| Value::Text(f(i).into())).collect::<Vec<_>>();
    let with_nulls = |mut v: Vec<Value>| {
        v.iter_mut().step_by(5).for_each(|x| *x = Value::Null);
        v
    };
    let mix = |i: i64| i.wrapping_mul(0x9E37_79B9_7F4A_7C15u64 as i64);
    let cases = vec![
        ("int_constant", ColumnType::Integer, int(|_| 7)),
        ("int_bitpack", ColumnType::Integer, int(|i| 1000 + (i * 7) % 13)),
        ("int_delta", ColumnType::Integer, int(|i| 1_700_000_000_000 + i * 1000 + i % 3)),
        ("int_runs", ColumnType::Integer, int(|i| if i < 24 { i64::MIN } else { i64::MAX })),
        ("int_dictionary", ColumnType::Integer, int(|i| [1, 1 << 40, -(1 << 50)][(i * i % 3) as usize])),
        ("int_raw", ColumnType::Integer, (0..48).map(|i| Value::Integer(mix(i))).collect()),
        ("int_nulls", ColumnType::Integer, with_nulls(int(|i| i))),
        ("int_all_null", ColumnType::Integer, vec![Value::Null; 48]),
        ("real_constant", ColumnType::Real, real(|_| -0.0)),
        ("real_decimal", ColumnType::Real, real(|i| i as f64 * 0.25 + 100.0)),
        ("real_shuffle", ColumnType::Real, real(|i| (i as f64).sqrt())),
        ("real_nulls", ColumnType::Real, with_nulls(real(|i| i as f64 / 10.0))),
        ("text_constant", ColumnType::Text, text(|_| "same".into())),
        ("text_dictionary", ColumnType::Text, text(|i| format!("host-{:02}", i % 4))),
        ("text_raw", ColumnType::Text, text(|i| format!("{}{}", i * 7919, "x".repeat((i % 5) as usize)))),
        ("text_nulls", ColumnType::Text, with_nulls(text(|i| format!("v{}", i % 9)))),
        ("blob_raw", ColumnType::Blob, (0..48u8).map(|i| Value::Blob(vec![i; (i % 4) as usize].into())).collect()),
    ];
    cases
        .into_iter()
        .map(|(name, ty, values)| {
            let mut out = vec![ty as u8 - 1];
            out.extend_from_slice(&(values.len() as u16).to_le_bytes());
            encode_column(ty, &values, &mut out).unwrap();
            (name.to_string(), out)
        })
        .collect()
}

fn block_seeds() -> Vec<(String, Vec<u8>)> {
    let hashes: Vec<(u64, u64, u32)> = (0..40).map(|i| (i * i * 1000, i / 16, (i % 16) as u32)).collect();
    let ints: Vec<_> = (0..40i64).map(|i| (vec![Value::Integer(i * 3)], i as u64 / 16, i as u32 % 16)).collect();
    let pairs: Vec<_> = (0..40i64)
        .map(|i| {
            let first = if i < 4 { Value::Null } else { Value::Text(format!("key-{:03}", i).into()) };
            (vec![first, Value::Real(i as f64)], 1, i as u32)
        })
        .collect();
    let mut out = Vec::new();
    for (suffix, profile) in [
        ("none", CompressionProfile::None),
        ("fast", CompressionProfile::Fast),
        ("balanced", CompressionProfile::Balanced),
    ] {
        let mut add = |name: &str, algo: CompressionAlgo, raw_len: u32, body: Vec<u8>| {
            let mut seed = vec![algo as u8];
            seed.extend_from_slice(&raw_len.to_le_bytes());
            seed.extend_from_slice(&body);
            out.push((format!("{}_{}", name, suffix), seed));
        };
        let (body, raw_len, algo, _) = encode_index_block(&hashes, profile).unwrap();
        add("hash", algo, raw_len, body);
        let (body, raw_len, algo, _) = encode_btree_block(&ints, 1, profile).unwrap();
        add("btree_int", algo, raw_len, body);
        let (body, raw_len, algo, _) = encode_btree_block(&pairs, 2, profile).unwrap();
        add("btree_composite", algo, raw_len, body);
        let raw = b"squishdb ".repeat(20);
        let (algo, body) = compress_bytes(&raw, profile).unwrap();
        add("bytes", algo, raw.len() as u32, body);
    }
    out
}

/// Returns the `.sqdb` seeds and the catalog bytes read back from them.
fn database_seeds(dir: &Path) -> (Vec<(String, Vec<u8>)>, Vec<(String, Vec<u8>)>) {
    let scripts = [
        ("empty", CompressionProfile::Balanced, String::new()),
        (
            "typed_rows",
            CompressionProfile::None,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b REAL, c TEXT, d BLOB);
             INSERT INTO t VALUES (1, 10, 1.5, 'a', X'00'), (2, -5, NULL, 'bb', X''), (3, NULL, -0.0, NULL, NULL);"
                .to_string(),
        ),
        (
            "indexes_constraints",
            CompressionProfile::Balanced,
            "CREATE TABLE p (id INTEGER PRIMARY KEY, k TEXT NOT NULL UNIQUE, n INTEGER DEFAULT 4 CHECK (n > 0));
             CREATE TABLE c (id INTEGER PRIMARY KEY, p_id INTEGER REFERENCES p(id) ON DELETE CASCADE, v REAL) CLUSTER BY (v);
             CREATE INDEX c_v ON c (p_id ASC, v DESC); CREATE INDEX p_k ON p USING HASH (k);
             INSERT INTO p (id, k) VALUES (1, 'one'), (2, 'two');
             INSERT INTO c VALUES (1, 1, 0.5), (2, 1, 1.5), (3, 2, 2.5);"
                .to_string(),
        ),
        (
            "deleted_rows",
            CompressionProfile::Fast,
            format!(
                "CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT);
                 INSERT INTO t VALUES {}; CHECKPOINT; DELETE FROM t WHERE id BETWEEN 5 AND 20;",
                (0..40).map(|i| format!("({}, 'k{}')", i, i % 6)).collect::<Vec<_>>().join(", ")
            ),
        ),
    ];
    let (mut dbs, mut catalogs) = (Vec::new(), Vec::new());
    for (name, compression, sql) in scripts {
        let path = dir.join(format!("{}.sqdb", name));
        let mut o = DbOptions::default();
        o.page_rows = 16;
        o.parallel_workers = 1;
        o.compression = compression;
        let mut db = Database::open_with_options(&path, o).unwrap();
        db.execute(&sql).unwrap();
        db.checkpoint().unwrap();
        drop(db);
        dbs.push((name.to_string(), std::fs::read(&path).unwrap()));
        let (mut storage, catalog) = StorageFile::open(&path).unwrap();
        catalogs.push((format!("{}_v5", name), catalog.serialize()));
        catalogs.push((format!("{}_v4", name), catalog.serialize_v4()));
        if name == "typed_rows" {
            storage.commit_catalog_v4_for_test(&catalog, compression).unwrap();
            drop(storage);
            dbs.push((format!("{}_v4", name), std::fs::read(&path).unwrap()));
        }
    }
    (dbs, catalogs)
}

#[test]
#[ignore = "rewrites fuzz/seeds"]
fn write_seeds() {
    let dir = std::env::temp_dir().join(format!("squishdb_write_seeds_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (open_file, catalog) = database_seeds(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    for (target, seeds) in [
        ("decode_column", column_seeds()),
        ("decode_blocks", block_seeds()),
        ("open_file", open_file),
        ("catalog", catalog),
    ] {
        let out = root().join("fuzz/seeds").join(target);
        std::fs::create_dir_all(&out).unwrap();
        for (name, bytes) in seeds {
            std::fs::write(out.join(name), bytes).unwrap();
        }
    }
}
