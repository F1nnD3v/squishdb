from pathlib import Path
import sqlite3
import tempfile
import unittest

import squishdb

KEYS = ["k, few", "u, k", "d, u", "few, d", "later, few, k", "k, r"]
RESTS = ["", "WHERE few <> 1", "WHERE u LIKE '%7%' AND k > 100"]
ENDS = ["ORDER BY {}", "HAVING c > 1 ORDER BY {}", "ORDER BY c DESC, {} LIMIT 12 OFFSET 3"]


class TestSeveralKeys(unittest.TestCase):
    def test_group_by_several_keys_matches_sqlite(self) -> None:
        rows = []
        for i in range(30_000):
            n = i * 7919 % 100_003
            keep = lambda every, v: None if n % every == 0 else v
            rows.append(
                (i, keep(11, n // 2), keep(7, n % 5 - 2), keep(9, n % 6 * 0.5), keep(8, ["", "a", "A"][n % 3]), keep(13, f"u{n // 3}"))
            )
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as lite:
            with squishdb.connect(Path(tmp) / "keys.sqdb", page_rows=512) as conn:
                for db in (conn, lite):
                    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, k INTEGER, few INTEGER, r REAL, d TEXT, u TEXT)")
                conn.bulk_insert("t", rows[:-3])
                conn.cursor().executemany("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?)", rows[-3:])
                lite.executemany("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?)", rows)
                for db in (conn, lite):
                    db.execute("ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7")
                    db.execute("DELETE FROM t WHERE id BETWEEN 1000 AND 3000")
                    db.execute("UPDATE t SET u = 'mine', later = NULL WHERE few = 2")
                for keys in KEYS:
                    for rest in RESTS:
                        for end in ENDS:
                            sql = (
                                f"SELECT {keys}, COUNT(*) AS c, SUM(id), AVG(few), MIN(d), MAX(r) FROM t {rest} "
                                f"GROUP BY {keys} {end.format(keys)}"
                            )
                            self.assertEqual(repr(conn.execute(sql).fetchall()), repr(lite.execute(sql).fetchall()), sql)


if __name__ == "__main__":
    unittest.main()
