from pathlib import Path
import math
import sqlite3
import tempfile
from threading import Thread
import unittest

import squishdb


class TestResults(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.path = Path(self.tmpdir.name) / "results.sqdb"
        self.conn = squishdb.connect(self.path)
        self.conn.execute("CREATE TABLE one (a INTEGER)")
        self.conn.execute("INSERT INTO one VALUES (1)")

    def tearDown(self) -> None:
        self.conn.close()
        self.tmpdir.cleanup()

    def test_values_at_the_size_limits(self) -> None:
        values = [None, 0, -1, 2**31 - 1, 2**31, -(2**31), -(2**31) - 1, 2**63 - 1, -(2**63),
                  0.0, -0.0, 5e-324, 1.7976931348623157e308, math.inf, -math.inf]
        for size in (0, 1, 255, 256, 65_535, 65_536, 3 << 20):
            values += ["x" * size, b"\xff" * size]
        values += ["a\0b", "\0", "é" * 128, "日本語 🚀", b"\0"]
        self.conn.execute("CREATE TABLE t (i INTEGER PRIMARY KEY, n INTEGER, r REAL, s TEXT, b BLOB)")
        columns = {int: 1, float: 2, str: 3, bytes: 4}
        rows = []
        for i, value in enumerate(values):
            row = [i, None, None, None, None]
            if value is not None:
                row[columns[type(value)]] = value
            rows.append(tuple(row))
        self.conn.insert_batch("t", rows)
        for stored in ("WAL", "page"):
            got = self.conn.execute("SELECT * FROM t ORDER BY i").fetchall()
            self.assertEqual([repr(r) for r in got], [repr(r) for r in rows], stored)
            self.conn.checkpoint()
        for value in values:
            self.assertEqual(repr(self.conn.execute("SELECT ? FROM one", (value,)).fetchone()), repr((value,)))

    def test_results_that_span_several_parts(self) -> None:
        rows = [(i, f"{i:0100}") for i in range(30_000)]
        self.conn.execute("CREATE TABLE t (i INTEGER PRIMARY KEY, s TEXT)")
        self.conn.bulk_insert("t", rows)
        sql = "SELECT i, s FROM t ORDER BY i"
        cur = self.conn.execute(sql)
        self.assertEqual(cur.rowcount, len(rows))
        self.assertEqual(cur.fetchall(), rows)

        big = "y" * (1 << 20)
        results = self.conn.execute_raw(
            f"{sql}; SELECT i FROM t WHERE i < 0; SELECT '{big}' FROM one; SELECT a AS \"{big}\" FROM one;"
            f"{sql}; DELETE FROM t WHERE i < 7; CREATE TABLE u (a INTEGER)"
        )
        self.assertEqual([r["kind"] for r in results], ["rows"] * 5 + ["affected", "message"])
        self.assertEqual(results[0], {"kind": "rows", "columns": ["i", "s"], "rows": rows})
        self.assertEqual(results[1], {"kind": "rows", "columns": ["i"], "rows": []})
        self.assertEqual(results[2]["rows"], [(big,)])
        self.assertEqual(results[3], {"kind": "rows", "columns": [big], "rows": [(1,)]})
        self.assertEqual(results[4], results[0])
        self.assertEqual(results[5]["affected"], 7)
        self.assertEqual(results[6]["message"], "Created table 'u'.")

    def test_rows_outlive_the_cursor_and_the_connection(self) -> None:
        cur = self.conn.execute("SELECT 'text', x'00ff', 1.5 FROM one")
        row = cur.fetchone()
        self.assertIsNone(cur.fetchone())
        cur.execute("SELECT 2 FROM one")
        cur.close()
        with self.assertRaises(squishdb.ProgrammingError):
            cur.fetchall()
        open_cursor = self.conn.execute("SELECT 3 FROM one")
        self.conn.close()
        self.assertEqual(open_cursor.fetchall(), [(3,)])
        self.assertEqual(row, ("text", b"\x00\xff", 1.5))
        with self.assertRaises(squishdb.ProgrammingError):
            open_cursor.execute("SELECT 4 FROM one")

    def test_indexed_text_lookups_equal_sqlite(self) -> None:
        lite = sqlite3.connect(":memory:")
        keys = ["a", "a", "A", "", None, None, "a\0b", "a\0", "é", "日本語", "x" * 5000, "it's"]
        rows = [(i, keys[i % len(keys)] if i % 3 else f"k{i:05}", i / 7) for i in range(6000)]
        for sql in ("CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT, v REAL)", "CREATE INDEX ix ON t (k)"):
            lite.execute(sql)
            self.conn.execute(sql)
        lite.executemany("INSERT INTO t VALUES (?, ?, ?)", rows)
        self.conn.bulk_insert("t", rows[:5000])
        self.conn.checkpoint()
        self.conn.insert_batch("t", rows[5000:])  # these stay in the WAL
        deleted, moved = (", ".join(map(str, range(0, 6000, step))) for step in (11, 13))
        for sql in (f"DELETE FROM t WHERE id IN ({deleted})",
                    f"UPDATE t SET k = 'moved' WHERE id IN ({moved})",
                    "UPDATE t SET v = -1.0 WHERE k = 'a'"):
            lite.execute(sql)
            self.conn.execute(sql)
        wanted = [*dict.fromkeys(keys), "moved", "missing", *(f"k{i:05}" for i in range(0, 6000, 37))]

        def check(conn: squishdb.Connection, errors: list) -> None:
            try:
                for key in wanted:
                    got = conn.execute("SELECT id, k, v FROM t WHERE k = ?", (key,)).fetchall()
                    self.assertEqual(sorted(got), expected[key])
            except BaseException as exc:
                errors.append(exc)

        query = "SELECT id, k, v FROM t WHERE k = ? ORDER BY id"
        expected = {key: lite.execute(query, (key,)).fetchall() for key in wanted}
        lite.close()
        errors: list = []
        for _ in range(2):
            threads = [Thread(target=check, args=(self.conn, errors)) for _ in range(4)]
            for thread in threads:
                thread.start()
            for thread in threads:
                thread.join()
            self.assertEqual(errors, [])
            self.conn.checkpoint()


if __name__ == "__main__":
    unittest.main()
