#![no_main]
use libfuzzer_sys::fuzz_target;
use squishdb::{Database, DbOptions};

// Fixed schema with data, then the fuzz input runs as SQL against it.
fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else { return };
    if s.to_ascii_uppercase().contains("BACKUP") {
        return;
    }
    let dir = std::env::temp_dir().join(format!("sqdb_fuzz_exec_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("f.sqdb");
    for suffix in ["", "-wal", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
    }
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
    let s = s.to_string();
    std::thread::scope(|sc| {
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn_scoped(sc, || {
                let _ = db.execute(&s);
            })
            .unwrap()
            .join()
            .unwrap();
    });
});
