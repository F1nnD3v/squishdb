from pathlib import Path
import sqlite3
import tempfile
import unittest

import squishdb

MAX = 2**63 - 1
MIN = -(2**63)
VALUES = [None, 0, 1, -1, 2, 3037000499, 3037000500, -3037000500, 2**62, -(2**62), MAX - 1, MAX, MIN + 1, MIN]
EXPRESSIONS = ["a + b", "a - b", "a * b", "-a", "a / b", "a + b - b", "a * b + 1", "CASE WHEN a < 9 THEN a + b END"]


class TestIntegerOverflow(unittest.TestCase):
    def test_fails_where_sqlite_returns_a_real(self) -> None:
        pairs = [(a, b) for a in VALUES for b in VALUES]
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as lite:
            with squishdb.connect(Path(tmp) / "overflow.sqdb", page_rows=16) as conn:
                for db in (conn, lite):
                    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, a INTEGER, b INTEGER)")
                    for i, pair in enumerate(pairs):
                        db.execute("INSERT INTO t VALUES (?, ?, ?)", (i, *pair))
                conn.execute("CHECKPOINT")
                failed = 0
                for expr in EXPRESSIONS:
                    kinds = lite.execute(f"SELECT id, typeof({expr}) FROM t").fetchall()
                    overflows = [i for i, kind in kinds if kind == "real"]
                    for i in overflows:
                        for item in (expr, f"SUM({expr})"):
                            with self.assertRaisesRegex(Exception, "(?i)integer overflow", msg=f"{item} {pairs[i]}"):
                                conn.execute(f"SELECT {item} FROM t WHERE id = {i}").fetchall()
                    failed += len(overflows)
                    # WHERE removes the rows that fail.
                    ids = ", ".join(map(str, overflows)) or "-1"
                    for sql in (
                        f"SELECT id, {expr} FROM t WHERE id NOT IN ({ids}) ORDER BY id",
                        f"SELECT {expr} AS k, COUNT(*) FROM t WHERE id NOT IN ({ids}) GROUP BY k ORDER BY k",
                        f"SELECT id FROM t WHERE {expr} > 5 AND id NOT IN ({ids}) ORDER BY id",
                    ):
                        self.assertEqual(conn.execute(sql).fetchall(), lite.execute(sql).fetchall(), sql)
                self.assertGreater(failed, 200)


if __name__ == "__main__":
    unittest.main()
