#![no_main]
use libfuzzer_sys::fuzz_target;
use squishdb::Database;

// Whole-file input: open, then read every table.
fuzz_target!(|data: &[u8]| {
    let dir = std::env::temp_dir().join(format!("sqdb_fuzz_open_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("f.sqdb");
    for suffix in ["-wal", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
    }
    std::fs::write(&path, data).unwrap();
    if let Ok(mut db) = Database::open_readonly(&path) {
        for t in db.table_names() {
            let _ = db.scan_all(&t);
            let _ = db.execute(&format!("SELECT COUNT(*) FROM {}", t));
        }
    }
});
