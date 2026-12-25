from pathlib import Path
import sqlite3
import tempfile
import unittest

import squishdb

GROUPS = ["i", "big", "d", "u", "later"]
ORDERS = ["c DESC, {}", "{}", "{} DESC", "m, {} DESC", "s DESC, {}"]
LIMITS = ["", "LIMIT 1", "LIMIT 6", "LIMIT 5 OFFSET 3", "LIMIT 10 OFFSET 900", "LIMIT 0"]
ROWS = ["i, id", "r DESC, id", "big, d DESC, id", "u, id DESC"]


class TestOrderLimit(unittest.TestCase):
    def test_order_and_limit_match_sqlite(self) -> None:
        texts = ["", "a", "A", "Google", "b"]
        reals = [0.0, 1e300, 0.5, -2.5]  # SQLite stores -0.0 as 0.0.
        bigs = [2**63 - 1, -(2**63), 2**53 + 1, 0]
        rows = []
        for k in range(600):
            n = k * 7919 % 10007
            keep = lambda every, v: None if n % every == 0 else v
            rows.append(
                (k, keep(5, n % 9 - 3), keep(6, bigs[n % 4]), keep(7, reals[n // 4 % 4]), keep(8, texts[n % 5]), keep(9, f"u{n % 400}"))
            )
        queries = [f"SELECT id, r, d FROM t ORDER BY {order} {limit}" for order in ROWS for limit in LIMITS]
        for where in ("", "WHERE i > 0", "WHERE d IN ('a', 'new') OR big IS NULL", "WHERE i * 2 > 1 AND r < 1"):
            for order in ["id DESC", "i DESC, r, id", "u DESC, d, id", "later, big DESC, id", "r * 2, id", "x DESC, id"]:
                head = f"SELECT *, i / 2 AS half, d AS x FROM t {where} ORDER BY {order}"
                queries += [f"{head} {limit}" for limit in LIMITS]
        for key in GROUPS:
            for order in ORDERS:
                for having in ("", "HAVING c > 1", "HAVING c <= 1"):
                    head = f"SELECT {key}, COUNT(*) AS c, MAX(id) AS m, SUM(i) AS s FROM t GROUP BY {key} {having}"
                    queries += [f"{head} ORDER BY {order.format(key)} {limit}" for limit in LIMITS]
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as lite:
            with squishdb.connect(Path(tmp) / "order.sqdb", page_rows=32) as conn:
                for db in (conn, lite):
                    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, i INTEGER, big INTEGER, r REAL, d TEXT, u TEXT)")
                conn.bulk_insert("t", rows[:-3])
                conn.cursor().executemany("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?)", rows[-3:])
                lite.executemany("INSERT INTO t VALUES (?, ?, ?, ?, ?, ?)", rows)
                for db in (conn, lite):
                    db.execute("ALTER TABLE t ADD COLUMN later INTEGER DEFAULT 7")
                    db.execute("DELETE FROM t WHERE id BETWEEN 64 AND 95")
                    db.execute("UPDATE t SET d = 'new', later = NULL WHERE id BETWEEN 200 AND 210")
                for sql in queries:
                    self.assertEqual(repr(conn.execute(sql).fetchall()), repr(lite.execute(sql).fetchall()), sql)


if __name__ == "__main__":
    unittest.main()
