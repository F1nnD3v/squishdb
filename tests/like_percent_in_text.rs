//! `LIKE` on text that contains a literal `%`, such as a URL-encoded string.

use squishdb::types::Value;
use squishdb::{Database, QueryResult};

fn matching_ids(db: &mut Database, pattern: &str) -> Vec<i64> {
    let sql = format!("SELECT id FROM t WHERE s LIKE '{pattern}' ORDER BY id;");
    match db.execute(&sql).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .map(|r| match r[0] {
                Value::Integer(id) => id,
                ref other => panic!("unexpected id {other:?}"),
            })
            .collect(),
        other => panic!("unexpected result {other:?}"),
    }
}

#[test]
fn a_percent_sign_in_the_text_does_not_use_up_the_wildcard() {
    let dir = std::env::temp_dir().join(format!("squishdb_like_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("like.sqdb");
    let mut db = Database::open(&path).unwrap();
    db.execute(
        "CREATE TABLE t (id INTEGER, s TEXT);
         INSERT INTO t VALUES (1, 'http://x/google%2Fmaps'), (2, '100% rust'), (3, '%'), (4, '%%a'), (5, 'rust'), (6, '');",
    )
    .unwrap();
    // The expected ids are the answers of SQLite. The second round reads the rows from pages.
    for round in 0..2 {
        assert_eq!(matching_ids(&mut db, "%google%"), [1], "round {round}");
        assert_eq!(matching_ids(&mut db, "100%rust"), [2]);
        assert_eq!(matching_ids(&mut db, "%"), [1, 2, 3, 4, 5, 6]);
        assert_eq!(matching_ids(&mut db, "%a"), [4]);
        assert_eq!(matching_ids(&mut db, "_"), [3]);
        assert_eq!(matching_ids(&mut db, "%_rust"), [2]);
        assert_eq!(matching_ids(&mut db, "r%t"), [5]);
        db.checkpoint().unwrap();
    }
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}
