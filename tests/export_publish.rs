//! File exports replace their destination in one step and never write to the source database.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use squishdb::storage::StorageFile;
use squishdb::types::{Error, Value};
use squishdb::{export_csv_file, CsvOptions, Database, DbOptions, QueryResult};

const ROWS: i64 = 4_000;

const FORMATS: &[&str] = &[
    "csv",
    "tsv",
    #[cfg(feature = "arrow")]
    "arrow",
    #[cfg(feature = "parquet")]
    "parquet",
];

/// A private directory per test, so leftover files are easy to spot.
fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("squishdb_export_{}_{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_db(path: &Path) {
    let opts = DbOptions {
        page_rows: 1_000,
        ..DbOptions::default()
    };
    let mut db = Database::open_with_options(path, opts).unwrap();
    db.execute("CREATE TABLE t (id INTEGER, s TEXT);").unwrap();
    let rows = (0..ROWS)
        .map(|i| {
            vec![
                Value::Integer(i),
                Value::Text(format!("{:x}", i * 7919 * 7919)),
            ]
        })
        .collect();
    db.bulk_insert("t", rows).unwrap();
    db.checkpoint().unwrap();
}

fn rows(db: &mut Database) -> Vec<String> {
    match db
        .execute("SELECT * FROM t ORDER BY id;")
        .unwrap()
        .remove(0)
    {
        QueryResult::Rows { rows, .. } => rows.iter().map(|r| format!("{:?}", r)).collect(),
        _ => panic!("no rows"),
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn cli_export(db: &Path, dst: &Path, format: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_squishdb"))
        .args([
            "export".as_ref(),
            db.as_os_str(),
            "t".as_ref(),
            dst.as_os_str(),
        ])
        .args(["--format", format])
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn unreadable_second_page_keeps_previous_export() {
    let dir = temp_dir("bad_page");
    let db = dir.join("t.sqdb");
    make_db(&db);
    let page = {
        let (_, catalog) = StorageFile::open_readonly(&db).unwrap();
        let pages = &catalog.tables[0].pages;
        assert!(pages.len() > 1);
        pages[1].clone()
    };
    let mut bytes = std::fs::read(&db).unwrap();
    bytes[(page.offset + page.stored_len as u64 - 1) as usize] ^= 0xff;
    std::fs::write(&db, &bytes).unwrap();

    for format in FORMATS {
        let dst = dir.join(format!("out.{}", format));
        std::fs::write(&dst, "previous export").unwrap();
        assert!(!cli_export(&db, &dst, format).status.success());
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"previous export",
            "{}",
            format
        );

        std::fs::remove_file(&dst).unwrap();
        let before = names(&dir);
        assert!(!cli_export(&db, &dst, format).status.success());
        assert_eq!(names(&dir), before, "{}", format);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `ulimit -f` makes the kernel fail the write after the first blocks have reached the file.
#[cfg(target_os = "linux")]
#[test]
fn write_failure_after_partial_output_keeps_previous_export() {
    let dir = temp_dir("write_fail");
    let db = dir.join("t.sqdb");
    make_db(&db);
    for format in FORMATS {
        let dst = dir.join(format!("out.{}", format));
        std::fs::write(&dst, "previous export").unwrap();
        let out = Command::new("sh")
            .args(["-c", "trap '' XFSZ; ulimit -f 8; exec \"$@\"", "sh"])
            .arg(env!("CARGO_BIN_EXE_squishdb"))
            .args([
                "export".as_ref(),
                db.as_os_str(),
                "t".as_ref(),
                dst.as_os_str(),
            ])
            .args(["--format", format])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{}", format);
        assert!(stderr(&out).contains("File too large"), "{}", stderr(&out));
        assert_eq!(
            std::fs::read(&dst).unwrap(),
            b"previous export",
            "{}",
            format
        );
        assert!(names(&dir).iter().all(|n| !n.contains("squishdb-export")));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn successful_export_replaces_longer_file_and_leaves_no_temporary() {
    let dir = temp_dir("overwrite");
    let db = dir.join("t.sqdb");
    make_db(&db);
    for format in FORMATS {
        let fresh = dir.join(format!("fresh.{}", format));
        let dst = dir.join(format!("out.{}", format));
        std::fs::write(&dst, vec![b'x'; 1 << 20]).unwrap();
        for path in [&fresh, &dst] {
            let out = cli_export(&db, path, format);
            assert!(out.status.success(), "{}", stderr(&out));
        }
        let body = std::fs::read(&fresh).unwrap();
        assert!(!body.is_empty() && body.len() < 1 << 20);
        assert_eq!(std::fs::read(&dst).unwrap(), body, "{}", format);
    }
    assert!(names(&dir).iter().all(|n| !n.contains("squishdb-export")));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn rejects_database_and_sidecar_destinations() {
    let dir = temp_dir("alias");
    let db_path = dir.join("t.sqdb");
    make_db(&db_path);
    let sub = dir.join("sub");
    std::fs::create_dir(&sub).unwrap();

    let mut aliases = vec![
        db_path.clone(),
        sub.join("..").join("t.sqdb"),
        // Sidecars are off limits even while they do not exist.
        dir.join("t.sqdb-wal"),
        dir.join("t.sqdb.lock"),
        dir.join("t.sqdb-mvcc.log"),
        dir.join("t.sqdb-mvcc.commit.lock"),
        dir.join("t.sqdb-mvcc.snap.lock"),
        dir.join("t.sqdb.vacuum"),
    ];
    if cfg!(any(unix, windows)) {
        let hard = dir.join("hard.csv");
        std::fs::hard_link(&db_path, &hard).unwrap();
        aliases.push(hard);
    }
    #[cfg(unix)]
    {
        let soft = dir.join("soft.csv");
        std::os::unix::fs::symlink("t.sqdb", &soft).unwrap();
        aliases.push(soft);
        let dangling = dir.join("dangling.csv");
        std::os::unix::fs::symlink("t.sqdb-mvcc.log", &dangling).unwrap();
        aliases.push(dangling);
    }

    let before = {
        let mut db = Database::open(&db_path).unwrap();
        rows(&mut db)
    };
    let bytes = std::fs::read(&db_path).unwrap();
    for dst in &aliases {
        for format in FORMATS {
            let out = cli_export(&db_path, dst, format);
            assert!(!out.status.success(), "{} {}", dst.display(), format);
            assert!(stderr(&out).contains("source database"), "{}", stderr(&out));
            assert!(
                std::fs::read(&db_path).unwrap() == bytes,
                "{}",
                dst.display()
            );
        }
    }

    // A writable handle with a live WAL row.
    let mut db = Database::open(&db_path).unwrap();
    db.execute("INSERT INTO t VALUES (-1, 'wal');").unwrap();
    let wal_alias = dir.join("wal.csv");
    if cfg!(any(unix, windows)) {
        std::fs::hard_link(dir.join("t.sqdb-wal"), &wal_alias).unwrap();
        aliases.push(wal_alias);
    }
    for dst in &aliases {
        let err = export_csv_file(&mut db, "t", dst, &CsvOptions::default()).unwrap_err();
        assert!(matches!(err, Error::InvalidData(_)), "{:?}", err);
    }
    drop(db);

    let mut db = Database::open(&db_path).unwrap();
    let mut expected = vec![format!(
        "{:?}",
        [Value::Integer(-1), Value::Text("wal".into())]
    )];
    expected.extend(before);
    assert_eq!(rows(&mut db), expected);
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn keeps_symlink_mode_and_device_destinations() {
    use std::os::unix::fs::{symlink, FileTypeExt, PermissionsExt};
    let dir = temp_dir("unix_dst");
    let db_path = dir.join("t.sqdb");
    make_db(&db_path);
    let mut db = Database::open(&db_path).unwrap();
    let opts = CsvOptions::default();

    // The link stays a link, its target gets the export and keeps its mode.
    let target = dir.join("target.csv");
    let link = dir.join("link.csv");
    std::fs::write(&target, "old").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    symlink("target.csv", &link).unwrap();
    export_csv_file(&mut db, "t", &link, &opts).unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
    let meta = std::fs::symlink_metadata(&target).unwrap();
    assert!(meta.is_file() && meta.len() > 3);
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);

    // A dangling link creates its target, a link loop fails.
    let new_link = dir.join("new.csv");
    symlink("created.csv", &new_link).unwrap();
    export_csv_file(&mut db, "t", &new_link, &opts).unwrap();
    assert!(dir.join("created.csv").is_file());
    let looped = dir.join("loop.csv");
    symlink("loop.csv", &looped).unwrap();
    assert!(export_csv_file(&mut db, "t", &looped, &opts).is_err());

    // Devices and pipes receive the bytes directly. A symlink keeps /dev/null itself safe here.
    let null = dir.join("null.csv");
    symlink("/dev/null", &null).unwrap();
    export_csv_file(&mut db, "t", &null, &opts).unwrap();
    assert!(std::fs::metadata("/dev/null")
        .unwrap()
        .file_type()
        .is_char_device());
    drop(db);
    let out = cli_export(&db_path, Path::new("/dev/stdout"), "csv");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(out.stdout.starts_with(b"id,s\n0,0\n"));

    std::fs::remove_dir_all(&dir).unwrap();
}
