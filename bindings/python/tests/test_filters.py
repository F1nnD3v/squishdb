from pathlib import Path
import sqlite3
import tempfile
import unittest

import squishdb

FILTERS = [
    "i <> 0", "i = 100", "i < 2.5", "i IS NULL", "NOT i > 1", "i IN (1, NULL)", "i NOT IN (1, 2)", "i > 1 OR d = 'a'",
    "big <> 9223372036854775807", "r <> 0.0", "r = -0.0", "d <> ''", "d LIKE '%G%'", "d IS NULL", "d > 'A' AND d <> 'a'",
    "u LIKE '%1%'", "later <> 7", "later IS NULL", "id <> 5 AND i <> 1", "i = later", "rowid > 100 AND d = 'a'",
]
COLUMNS = ["*", "id", "d, u", "r, i, r", "1", "later, big"]


class TestFilters(unittest.TestCase):
    def test_filtered_scans_match_sqlite(self) -> None:
        texts = ["", "a", "A", "Google", "b"]
        reals = [0.0, 1e300, 0.5, -2.5]  # SQLite stores -0.0 as 0.0.
        bigs = [2**63 - 1, -(2**63), 2**53 + 1, 0]
        rows = []
        for k in range(600):
            n = k * 7919 % 10007
            keep = lambda every, v: None if n % every == 0 else v
            rows.append(
                (k, keep(5, n % 9 - 3), keep(6, bigs[n % 4]), keep(7, reals[n // 4 % 4]), keep(8, texts[n % 5]), keep(9, f"u{n}"))
            )
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as lite:
            with squishdb.connect(Path(tmp) / "filter.sqdb", page_rows=32) as conn:
                for db in (conn, lite):
                    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, big INTEGER, r REAL, d TEXT, u TEXT)")
                conn.bulk_insert("t", rows[:-3])
                conn.cursor().executemany("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?)", rows[-3:])
                lite.executemany("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?)", rows)
                for db in (conn, lite):
                    db.execute("ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7")
                    db.execute("DELETE FROM t WHERE id BETWEEN 64 AND 95")
                    db.execute("UPDATE t SET d = 'new', later = NULL WHERE id BETWEEN 200 AND 210")
                for where in FILTERS:
                    for columns in COLUMNS:
                        sql = f"SELECT {columns} FROM t WHERE {where} ORDER BY id"
                        self.assertEqual(repr(conn.execute(sql).fetchall()), repr(lite.execute(sql).fetchall()), sql)


if __name__ == "__main__":
    unittest.main()
