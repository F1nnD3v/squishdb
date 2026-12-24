#!/usr/bin/env python3
"""Write the synthetic SQLite files in fuzz/seeds/sqlite_import."""
import sqlite3
from pathlib import Path

OUT = Path(__file__).resolve().parent / "seeds" / "sqlite_import"

SEEDS = {
    "typed_rows": (
        "UTF-8",
        """CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b REAL, c TEXT, d BLOB);
           INSERT INTO t VALUES (1, 10, 1.5, 'a', X'00'), (2, -5, NULL, 'bb', X''),
             (3, 9223372036854775807, 1e308, NULL, NULL), (4, 0, 2.0, 'mixed', 'text in blob');""",
    ),
    "interior_pages": (
        "UTF-8",
        """CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT); CREATE INDEX t_k ON t (k DESC);
           WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60)
           INSERT INTO t SELECT i, 'row number ' || i FROM n;""",
    ),
    "overflow_page": (
        "UTF-8",
        "CREATE TABLE t (id INTEGER PRIMARY KEY, body TEXT); INSERT INTO t VALUES (1, printf('%.900c', 'z'));",
    ),
    "without_rowid": (
        "UTF-8",
        """CREATE TABLE t (k TEXT, n INTEGER, v REAL, PRIMARY KEY (k, n)) WITHOUT ROWID;
           INSERT INTO t VALUES ('a', 1, 0.5), ('a', 2, 1.5), ('b', 1, NULL);""",
    ),
    "utf16": ("UTF-16le", "CREATE TABLE t (id INTEGER PRIMARY KEY, s TEXT); INSERT INTO t VALUES (1, 'h\u00e9llo');"),
    "constraints_added_column": (
        "UTF-8",
        """CREATE TABLE p (id INTEGER PRIMARY KEY, k TEXT NOT NULL UNIQUE, n INTEGER DEFAULT 4 CHECK (n > 0));
           CREATE TABLE c (id INTEGER PRIMARY KEY, p_id INTEGER REFERENCES p(id) ON DELETE CASCADE);
           INSERT INTO p (id, k) VALUES (1, 'one'), (2, 'two'); INSERT INTO c VALUES (1, 1);
           ALTER TABLE p ADD COLUMN extra TEXT DEFAULT 'x';""",
    ),
}

OUT.mkdir(parents=True, exist_ok=True)
for name, (encoding, script) in SEEDS.items():
    path = OUT / name
    path.unlink(missing_ok=True)
    con = sqlite3.connect(path)
    con.execute("PRAGMA page_size = 512")
    con.execute(f"PRAGMA encoding = '{encoding}'")
    con.executescript(script)
    con.close()
