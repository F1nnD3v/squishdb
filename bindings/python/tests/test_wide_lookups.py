from pathlib import Path
import random
import sqlite3
import tempfile
import unittest

import squishdb


class TestWideLookups(unittest.TestCase):
    def test_random_lookups_match_sqlite(self) -> None:
        """40 pages with 30 columns, more than the 512 columns that the cache always holds."""
        rng = random.Random(3)
        types = ["TEXT" if c % 2 else "INTEGER" for c in range(29)]
        ddl = "CREATE TABLE t (id INTEGER PRIMARY KEY, " + ", ".join(f"c{c} {t}" for c, t in enumerate(types)) + ")"
        rows = [
            (i, *(None if rng.random() < 0.1 else f"{i}-{c}" if c % 2 else i * c for c in range(29))) for i in range(1280)
        ]
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as lite:
            with squishdb.connect(Path(tmp) / "wide.sqdb", page_rows=32) as conn:
                conn.execute(ddl)
                lite.execute(ddl)
                conn.bulk_insert("t", rows)
                lite.executemany(f"INSERT INTO t VALUES ({', '.join('?' * 30)})", rows)
                changes = ["UPDATE t SET c1 = 'new' WHERE id < 90", "DELETE FROM t WHERE id BETWEEN 300 AND 400"]
                for change in (None, *changes):
                    if change:
                        conn.execute(change)
                        lite.execute(change)
                    for _ in range(2500):
                        sql = f"SELECT * FROM t WHERE id = {rng.randrange(1300)}"
                        self.assertEqual(conn.execute(sql).fetchall(), lite.execute(sql).fetchall(), sql)


if __name__ == "__main__":
    unittest.main()
