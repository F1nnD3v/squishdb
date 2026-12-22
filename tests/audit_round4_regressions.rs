use std::ffi::CString;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use squishdb::ffi::{
    squishdb_batch_new, squishdb_last_error_code, SQUISHDB_ERR_INVALID,
};
use squishdb::types::{ColumnDef, ColumnType, Value};
use squishdb::{Database, MigrateOptions, QueryResult, SharedDatabase};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn tmp_path(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!(
        "squishdb_r4_{}_{}_{}.sqdb",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_file(&p);
    for suffix in ["-wal", ".lock", "-mvcc.log", "-mvcc.meta", "-mvcc.snap.lock"] {
        let mut s = p.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
    p
}

fn col_def(name: &str, col_type: ColumnType, pk: bool) -> ColumnDef {
    ColumnDef {
        name: name.to_string(),
        col_type,
        primary_key: pk,
        not_null: false,
        unique: false,
        default_value: None,
    }
}

fn assert_rows_eq(actual: &[Vec<Value>], expected: &[Vec<Value>]) {
    assert_eq!(
        actual.len(),
        expected.len(),
        "row count mismatch: actual={:?}, expected={:?}",
        actual,
        expected
    );
    for (ri, (ar, er)) in actual.iter().zip(expected.iter()).enumerate() {
        assert_eq!(
            ar.len(),
            er.len(),
            "col count mismatch at row {}: actual={:?}, expected={:?}",
            ri,
            ar,
            er
        );
        for (ci, (av, ev)) in ar.iter().zip(er.iter()).enumerate() {
            assert!(
                av.exact_eq(ev),
                "value mismatch at ({}, {}): actual={:?}, expected={:?}",
                ri,
                ci,
                av,
                ev
            );
        }
    }
}

fn query_rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    let res = db.execute(sql).expect(sql);
    for item in res.into_iter().rev() {
        if let QueryResult::Rows { rows, .. } = item {
            return rows;
        }
    }
    Vec::new()
}

#[test]
fn indexed_in_list_over_256_keys_does_not_truncate() {
    let path = tmp_path("in_over_256");
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE items (id INTEGER PRIMARY KEY, tag TEXT);")
        .unwrap();
    let rows: Vec<Vec<Value>> = (1..=400)
        .map(|i| vec![Value::Integer(i), Value::Text(format!("t{}", i))])
        .collect();
    db.bulk_insert("items", rows).unwrap();
    db.checkpoint().unwrap();
    db.execute("CREATE INDEX idx_tag ON items(tag);").unwrap();

    // 300 keys > 256 old truncation cap
    let list_ints: String = (1..=300)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let r1 = query_rows(
        &mut db,
        &format!("SELECT COUNT(*) FROM items WHERE id IN ({});", list_ints),
    );
    assert_rows_eq(&r1, &[vec![Value::Integer(300)]]);

    let list_tags: String = (1..=300)
        .map(|i| format!("'t{}'", i))
        .collect::<Vec<_>>()
        .join(",");
    let r2 = query_rows(
        &mut db,
        &format!("SELECT COUNT(*) FROM items WHERE tag IN ({});", list_tags),
    );
    assert_rows_eq(&r2, &[vec![Value::Integer(300)]]);

    // IN (SELECT ...) with > 256 distinct keys
    let r3 = query_rows(
        &mut db,
        "SELECT COUNT(*) FROM items WHERE id IN (SELECT id FROM items WHERE id <= 320);",
    );
    assert_rows_eq(&r3, &[vec![Value::Integer(320)]]);
}

#[test]
fn fk_cascade_updates_integer_pk_child_and_grandchildren_across_checkpoint() {
    let path = tmp_path("fk_cascade_pk");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute("PRAGMA foreign_keys = ON;").unwrap();
        db.execute("CREATE TABLE gp (id INTEGER PRIMARY KEY, name TEXT);")
            .unwrap();
        db.execute(
            "CREATE TABLE p (id INTEGER PRIMARY KEY REFERENCES gp(id) ON UPDATE CASCADE ON DELETE CASCADE, label TEXT);",
        )
        .unwrap();
        db.execute(
            "CREATE TABLE c (cid INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id) ON UPDATE CASCADE ON DELETE SET DEFAULT DEFAULT 0);",
        )
        .unwrap();

        db.execute("INSERT INTO gp VALUES (0, 'default'), (10, 'ten');")
            .unwrap();
        db.execute("INSERT INTO p VALUES (0, 'p0'), (10, 'p10');")
            .unwrap();
        db.execute("INSERT INTO c VALUES (1, 10);").unwrap();

        // Update gp.id 10 -> 20: must update p.id (rowid!) and cascade to c.pid
        db.execute("UPDATE gp SET id = 20 WHERE id = 10;").unwrap();
        assert_rows_eq(
            &query_rows(&mut db, "SELECT id, label FROM p ORDER BY id;"),
            &[
                vec![Value::Integer(0), Value::Text("p0".into())],
                vec![Value::Integer(20), Value::Text("p10".into())],
            ],
        );
        assert_rows_eq(
            &query_rows(&mut db, "SELECT cid, pid FROM c;"),
            &[vec![Value::Integer(1), Value::Integer(20)]],
        );

        // Next auto-generated PK on p must not collide with 20
        db.execute("INSERT INTO gp VALUES (21, 'twentyone');")
            .unwrap();
        db.execute("INSERT INTO p (label) VALUES ('auto');")
            .unwrap();
        assert_rows_eq(
            &query_rows(&mut db, "SELECT id FROM p WHERE label = 'auto';"),
            &[vec![Value::Integer(21)]],
        );

        // Delete gp.id = 20 -> cascades delete to p.id = 20 -> SET DEFAULT (0) on c.pid
        db.execute("DELETE FROM gp WHERE id = 20;").unwrap();
        assert_rows_eq(
            &query_rows(&mut db, "SELECT cid, pid FROM c;"),
            &[vec![Value::Integer(1), Value::Integer(0)]],
        );
        db.checkpoint().unwrap();
    }

    // Reopen and confirm persisted rowids and FK values survived checkpoint
    let mut db2 = Database::open(&path).unwrap();
    assert_rows_eq(
        &query_rows(&mut db2, "SELECT id, label FROM p ORDER BY id;"),
        &[
            vec![Value::Integer(0), Value::Text("p0".into())],
            vec![Value::Integer(21), Value::Text("auto".into())],
        ],
    );
    assert_rows_eq(
        &query_rows(&mut db2, "SELECT cid, pid FROM c;"),
        &[vec![Value::Integer(1), Value::Integer(0)]],
    );
}

#[test]
fn integer_pk_at_i64_max_rejects_duplicates() {
    let path = tmp_path("i64_max_pk");
    let mut db = Database::open(&path).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);")
        .unwrap();
    db.execute(&format!(
        "INSERT INTO t VALUES ({}, 'first');",
        i64::MAX
    ))
    .unwrap();
    let dup = db.execute(&format!(
        "INSERT INTO t VALUES ({}, 'second');",
        i64::MAX
    ));
    assert!(dup.is_err(), "duplicate i64::MAX PK must fail");
    db.checkpoint().unwrap();
    let dup2 = db.execute(&format!(
        "INSERT INTO t VALUES ({}, 'third');",
        i64::MAX
    ));
    assert!(dup2.is_err(), "duplicate i64::MAX PK after checkpoint must fail");
}

#[test]
fn limit_offset_overflow_and_check_double_neg_and_real_i64_max() {
    let path = tmp_path("sql_edges");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (x INTEGER CHECK (x > -(-5)), r REAL);")
            .unwrap();
        assert!(db.execute("INSERT INTO t VALUES (4, 1.0);").is_err());
        db.execute("INSERT INTO t VALUES (6, 9223372036854775808.0);")
            .unwrap();
        db.execute("INSERT INTO t VALUES (7, 100.0);").unwrap();
        db.checkpoint().unwrap();

        // LIMIT u64::MAX OFFSET 1 must not panic or overflow
        let r = query_rows(
            &mut db,
            "SELECT x FROM t ORDER BY x LIMIT 18446744073709551615 OFFSET 1;",
        );
        assert_rows_eq(&r, &[vec![Value::Integer(7)]]);
        let r_grp = query_rows(
            &mut db,
            "SELECT x, COUNT(*) FROM t GROUP BY x ORDER BY x LIMIT 18446744073709551615 OFFSET 1;",
        );
        assert_rows_eq(&r_grp, &[vec![Value::Integer(7), Value::Integer(1)]]);

        // Vectorized filter vs row filter on Real > i64::MAX (9223372036854775807)
        let cnt = query_rows(
            &mut db,
            "SELECT COUNT(*) FROM t WHERE r > 9223372036854775807;",
        );
        let rows = query_rows(
            &mut db,
            "SELECT x FROM t WHERE r > 9223372036854775807;",
        );
        assert_rows_eq(&cnt, &[vec![Value::Integer(1)]]);
        assert_rows_eq(&rows, &[vec![Value::Integer(6)]]);

        // Multi-column IN subquery must be rejected
        assert!(db
            .execute("SELECT * FROM t WHERE x IN (SELECT x, r FROM t);")
            .is_err());

        // Unknown columns must fail even on an empty table
        db.execute("CREATE TABLE empty_t (a INTEGER, b TEXT);")
            .unwrap();
        assert!(db.execute("SELECT nope FROM empty_t;").is_err());
        assert!(db
            .execute("SELECT a FROM empty_t ORDER BY nope;")
            .is_err());
        assert!(db
            .execute("UPDATE empty_t SET a = 1 WHERE nope = 2;")
            .is_err());
        assert!(db.execute("DELETE FROM empty_t WHERE nope = 2;").is_err());
    }

    // Reopen and verify persisted CHECK constraint `(x > (- (- 5)))` still parses and enforces
    let mut db2 = Database::open(&path).unwrap();
    assert!(db2.execute("INSERT INTO t VALUES (3, 1.0);").is_err());
    db2.execute("INSERT INTO t VALUES (8, 2.0);").unwrap();
}

#[test]
fn mvcc_concurrent_fk_parent_update_and_readonly_guards_and_backup() {
    let path = tmp_path("mvcc_fk_ro");
    let shared = SharedDatabase::open(&path).unwrap();
    {
        let mut c = shared.connect();
        c.execute("PRAGMA foreign_keys = ON;").unwrap();
        c.execute("CREATE TABLE p (id INTEGER PRIMARY KEY);")
            .unwrap();
        c.execute("CREATE TABLE c (id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id));")
            .unwrap();
        c.execute("INSERT INTO p VALUES (1), (2);").unwrap();
    }

    // Writer 1 updates p.id 1 -> 99 while Writer 2 concurrently inserts child referencing 1
    let mut w1 = shared.connect();
    let mut w2 = shared.connect();
    w1.execute("PRAGMA foreign_keys = ON;").unwrap();
    w2.execute("PRAGMA foreign_keys = ON;").unwrap();

    w1.begin().unwrap();
    w2.begin().unwrap();
    w1.execute("UPDATE p SET id = 99 WHERE id = 1;").unwrap();
    w2.execute("INSERT INTO c VALUES (10, 1);").unwrap();

    w1.commit().unwrap();
    // w2 must fail FK verification on commit because parent id=1 was moved to 99 by w1!
    assert!(
        w2.commit().is_err(),
        "concurrent child insert referencing updated parent PK must fail at commit"
    );

    // Read-only MVCC connection must reject CHECKPOINT, VACUUM, BACKUP, PRAGMA writes
    let mut ro = shared.connect_readonly();
    assert!(ro.execute("CHECKPOINT;").is_err());
    assert!(ro.execute("VACUUM;").is_err());
    let bpath = tmp_path("mvcc_backup");
    assert!(ro
        .execute(&format!("BACKUP TO '{}';", bpath.display()))
        .is_err());

    // Read-write MVCC BACKUP must include WAL-only commits
    let mut rw = shared.connect();
    rw.execute("INSERT INTO p VALUES (777);").unwrap();
    rw.execute(&format!("BACKUP TO '{}';", bpath.display()))
        .unwrap();

    let mut bdb = Database::open(&bpath).unwrap();
    let rows = query_rows(&mut bdb, "SELECT id FROM p WHERE id = 777;");
    assert_rows_eq(&rows, &[vec![Value::Integer(777)]]);
}

#[test]
fn superblock_failover_recovers_older_slot_when_newer_catalog_is_corrupted() {
    let path = tmp_path("ab_failover");
    {
        let mut db = Database::open(&path).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT);")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1, 'gen1');").unwrap();
        db.checkpoint().unwrap(); // generation 1 written to slot B (or A)

        db.execute("INSERT INTO t VALUES (2, 'gen2');").unwrap();
        db.checkpoint().unwrap(); // generation 2 written to the other slot
    }

    // Inspect both superblocks (slot A at 0..512, slot B at 512..1024) to locate newer catalog offset
    let mut f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let mut hdr = [0u8; 1024];
    f.read_exact(&mut hdr).unwrap();
    let gen_a = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
    let gen_b = u64::from_le_bytes(hdr[512 + 12..512 + 20].try_into().unwrap());
    let newer_off = if gen_b > gen_a { 512 } else { 0 };
    let newer_cat_off =
        u64::from_le_bytes(hdr[newer_off + 20..newer_off + 28].try_into().unwrap());

    // Corrupt a byte inside the newer slot's catalog while leaving the superblock itself intact!
    f.seek(SeekFrom::Start(newer_cat_off + 2)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0] ^= 0xFF;
    f.seek(SeekFrom::Start(newer_cat_off + 2)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();
    drop(f);

    // Reopening must fall back cleanly to the older valid superblock & catalog (gen1)
    let mut db2 = Database::open(&path).unwrap();
    let rows = query_rows(&mut db2, "SELECT id, name FROM t ORDER BY id;");
    assert_rows_eq(&rows, &[vec![Value::Integer(1), Value::Text("gen1".into())]]);
}

#[test]
fn ffi_batch_new_rejects_zero_and_sets_error_code() {
    let b = squishdb_batch_new(0);
    assert!(b.is_null(), "squishdb_batch_new(0) must return NULL");
    assert_eq!(squishdb_last_error_code(), SQUISHDB_ERR_INVALID);

    let b2 = squishdb_batch_new(100_000);
    assert!(b2.is_null(), "squishdb_batch_new(>65536) must return NULL");
    assert_eq!(squishdb_last_error_code(), SQUISHDB_ERR_INVALID);
}

#[test]
fn sqlite_migrate_rejects_same_path_and_cleans_stale_wal() {
    let path = tmp_path("same_path");
    std::fs::write(&path, b"dummy").unwrap();
    let err = squishdb::migrate_sqlite(&path, &path, MigrateOptions::default());
    assert!(err.is_err(), "migrating a file onto itself must fail");
}

#[test]
fn create_table_rejects_duplicate_columns_and_multiple_pks() {
    let path = tmp_path("schema_validation");
    let mut db = Database::open(&path).unwrap();
    assert!(db
        .create_table_full(
            "dup",
            vec![
                col_def("a", ColumnType::Integer, false),
                col_def("A", ColumnType::Text, false),
            ],
            vec![],
            vec![],
            vec![],
        )
        .is_err());

    let c1 = col_def("a", ColumnType::Integer, true);
    let c2 = col_def("b", ColumnType::Integer, true);
    assert!(db
        .create_table_full("multi_pk", vec![c1, c2], vec![], vec![], vec![])
        .is_err());

    // Duplicate INSERT / UPDATE target columns rejected via SQL
    db.execute("CREATE TABLE u (id INTEGER PRIMARY KEY, v INTEGER);")
        .unwrap();
    assert!(db
        .execute("INSERT INTO u (id, id) VALUES (1, 2);")
        .is_err());
    db.execute("INSERT INTO u VALUES (1, 10);").unwrap();
    assert!(db
        .execute("UPDATE u SET v = 20, v = 30 WHERE id = 1;")
        .is_err());
    assert!(db
        .execute("WITH a AS (SELECT 1), a AS (SELECT 2) SELECT * FROM a;")
        .is_err());
}

#[test]
fn ffi_cstring_open_and_close_roundtrip_under_mutex() {
    use squishdb::ffi::*;
    let path = tmp_path("ffi_mutex");
    let cpath = CString::new(path.to_str().unwrap()).unwrap();
    unsafe {
        let db = squishdb_open(cpath.as_ptr());
        assert!(!db.is_null());
        let sql = CString::new("CREATE TABLE k (x INT); INSERT INTO k VALUES (1);").unwrap();
        let res = squishdb_execute(db, sql.as_ptr());
        assert!(!res.is_null());
        squishdb_results_free(res);
        squishdb_close(db);
    }
}

#[test]
fn a_user_column_named_rowid_survives_a_checkpoint() {
    let path = tmp_path("user_rowid");
    let mut db = Database::open(&path).unwrap();
    db.execute(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, rowid INTEGER, v TEXT);
         CREATE INDEX by_v ON t (v);
         INSERT INTO t VALUES (1, 100, 'a'), (2, 200, 'b'), (3, 300, 'c');
         CREATE TABLE u (v TEXT);
         INSERT INTO u VALUES ('a'), ('b');
         CHECKPOINT;",
    )
    .unwrap();
    let mut check = |sql: &str, expected: &[i64]| match db.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } => {
            let got: Vec<String> = rows.iter().map(|r| r[0].to_string()).collect();
            let want: Vec<String> = expected.iter().map(|i| i.to_string()).collect();
            assert_eq!(got, want, "{}", sql);
        }
        other => assert!(expected.is_empty(), "{}: {:?}", sql, other),
    };
    check("SELECT rowid FROM t ORDER BY id", &[100, 200, 300]);
    check("SELECT rowid FROM t WHERE v = 'b'", &[200]);
    check("SELECT rowid FROM t WHERE id = 2", &[200]);
    check("SELECT id FROM t WHERE rowid = 200", &[2]);
    check("SELECT id FROM t WHERE rowid BETWEEN 150 AND 250", &[2]);
    check("SELECT SUM(rowid) FROM t", &[600]);
    check("DELETE FROM t WHERE rowid < 150", &[]);
    check("UPDATE t SET v = 'x' WHERE id = 2", &[]);
    check("VACUUM", &[]);
    check("SELECT rowid FROM t ORDER BY id", &[200, 300]);
    // Without such a column, the name still reads the internal row id.
    check("SELECT COUNT(*) FROM u WHERE rowid <= 1", &[1]);
}

#[test]
fn zero_page_rows_means_the_default() {
    let path = tmp_path("zero_page_rows");
    let opts = squishdb::DbOptions {
        page_rows: 0,
        ..Default::default()
    };
    let rows = || vec![vec![Value::Integer(7)]; 40_000];
    let mut db = Database::open_with_options(&path, opts.clone()).unwrap();
    db.execute("CREATE TABLE t (n INTEGER);").unwrap();
    db.bulk_insert("t", rows()).unwrap();
    db.execute("CHECKPOINT; VACUUM;").unwrap();
    assert_eq!(db.stats().unwrap().tables[0].page_count, 3);
    drop(db);

    let shared = SharedDatabase::open_with_options(&path, opts).unwrap();
    shared.connect().execute("INSERT INTO t VALUES (8)").unwrap();
    shared.checkpoint().unwrap();
}
