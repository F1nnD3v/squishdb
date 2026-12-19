#![no_main]
use libfuzzer_sys::fuzz_target;
use squishdb::{migrate_sqlite, MigrateOptions};

// Input is a SQLite 3 file. Migration must fail cleanly on malformed pages.
fuzz_target!(|data: &[u8]| {
    let dir = std::env::temp_dir().join(format!("sqdb_fuzz_sqlite_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let src = dir.join("in.sqlite");
    let dst = dir.join("out.sqdb");
    for p in [format!("{}", dst.display()), format!("{}-wal", dst.display()), format!("{}.lock", dst.display()), format!("{}-wal", src.display())] {
        let _ = std::fs::remove_file(p);
    }
    std::fs::write(&src, data).unwrap();
    let _ = migrate_sqlite(&src, &dst, MigrateOptions::default());
});
