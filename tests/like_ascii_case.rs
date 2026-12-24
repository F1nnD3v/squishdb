//! `LIKE` folds case for ASCII letters only, and `_` matches one character, as in SQLite.

use squishdb::types::Value;
use squishdb::{Database, QueryResult};

const TEXTS: [&str; 23] = [
    "Émile", "émile", "İ", "i", "I", "ÉCOLE", "école", "Straße", "STRASSE", "ΣΑΣ", "σας", "K", "k",
    "\u{212a}", // Kelvin sign, which Unicode lowercases to an ASCII 'k'
    "日本", "a%b", "é",
    "e\u{301}", // 'e' and a combining accent, two characters
    "", "ß", "😀x", "Ünal ABC", "ünal abc",
];

/// Pattern, then the indexes in `TEXTS` that Python's `sqlite3` (SQLite 3.43.1) matches.
const CASES: [(&str, &[i64]); 22] = [
    ("é%", &[1, 6, 16]),
    ("É%", &[0, 5]),
    ("_", &[2, 3, 4, 11, 12, 13, 16, 19]),
    ("__", &[14, 17, 20]),
    ("i", &[3, 4]),
    ("İ", &[2]),
    ("%COLE", &[5, 6]),
    ("_cole", &[5, 6]),
    ("stra_e", &[7]),
    ("STRA%", &[7, 8]),
    ("%ß%", &[7, 19]),
    ("σ%", &[10]),
    ("Σ__", &[9]),
    ("k", &[11, 12]),
    ("\u{212a}", &[13]),
    ("日_", &[14]),
    ("a%b", &[15]),
    ("", &[18]),
    ("_X", &[20]),
    ("%ABC", &[21, 22]),
    ("ü%Abc", &[22]),
    ("Ü% abc", &[21]),
];

fn integers(db: &mut Database, sql: &str) -> Vec<i64> {
    match db.execute(sql).unwrap().pop().unwrap() {
        QueryResult::Rows { rows, .. } => rows
            .iter()
            .flatten()
            .map(|v| match v {
                Value::Integer(n) => *n,
                other => panic!("unexpected value {other:?}"),
            })
            .collect(),
        other => panic!("unexpected result {other:?}"),
    }
}

#[test]
fn like_matches_the_same_rows_as_sqlite() {
    let dir = std::env::temp_dir().join(format!("squishdb_like_case_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut db = Database::open(dir.join("like.sqdb")).unwrap();
    db.execute("CREATE TABLE t (id INTEGER, s TEXT);").unwrap();
    for (id, text) in TEXTS.iter().enumerate() {
        db.execute(&format!("INSERT INTO t VALUES ({id}, '{text}');")).unwrap();
    }
    let mut wrong = Vec::new();
    for round in ["buffered", "checkpointed"] {
        for (pattern, expected) in CASES {
            let sql = format!("SELECT id FROM t WHERE s LIKE '{pattern}' ORDER BY id;");
            let got = integers(&mut db, &sql);
            if got != expected {
                wrong.push(format!("{round} {pattern:?}: got {got:?}, SQLite {expected:?}"));
            }
        }
        db.checkpoint().unwrap();
    }
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
