from pathlib import Path
import sqlite3
import tempfile
import unittest

import squishdb

SCHEMA = [
    "CREATE TABLE a (pad TEXT, id INTEGER PRIMARY KEY, k INTEGER, v REAL, name TEXT)",
    "CREATE TABLE b (id INTEGER, k INTEGER, v TEXT, only_b REAL, wide TEXT)",
    "CREATE TABLE c (k INTEGER, label TEXT)",
]
JOINS = [
    "a JOIN b ON a.id = b.id",
    "a JOIN b ON b.k = a.k AND a.id > b.id",
    "a LEFT JOIN b ON a.id = b.id",
    "a LEFT JOIN b ON a.k = b.k AND b.only_b > 20",
    "a JOIN b ON a.id = b.id JOIN c ON c.k = b.k",
    "a LEFT JOIN b ON a.id = b.id LEFT JOIN c ON c.k = b.k",
    "a JOIN b ON a.id = b.id AND a.k = b.k",
    "a JOIN b ON a.v = b.only_b",
    "a JOIN b ON a.id = b.only_b",
    "b JOIN a ON a.id = b.id AND a.id < 9 JOIN c ON c.k = a.k",
    "a JOIN b ON a.k = b.k AND ((a.name = 'n1' AND b.v = '1') OR (b.v = '2' AND a.id > 20) OR a.id < 9)",
]
ITEMS = [
    "COUNT(*)", "*", "b.*", "a.id, b.v", "b.only_b, b.k", "a.name, wide", "SUM(b.id), MAX(b.v), MIN(a.pad)",
    "a.v + b.id", "CASE WHEN b.k > 3 THEN b.v ELSE wide END",
]
GROUPS = ["b.v", "a.name, b.k", "b.only_b, a.v", "a.k, b.v, wide"]
FILTERS = ["", " WHERE b.k <> 2", " WHERE only_b IS NULL", " WHERE a.name = 'n1' OR b.k = 4", " WHERE a.pad LIKE '%1%'"]


class TestJoinColumns(unittest.TestCase):
    def test_joins_match_sqlite(self) -> None:
        a = [(f"pad {i}", i, i % 11 if i % 7 else None, i / 4, f"n{i % 13}") for i in range(150)]
        b = [(i % 40, i % 9 if i % 7 else None, str(i % 4), i / 2 if i % 5 else None, f"w{i}") for i in range(130)]
        c = [(i, f"label {i}") for i in range(8)]
        with tempfile.TemporaryDirectory() as tmp, sqlite3.connect(":memory:") as lite:
            with squishdb.connect(Path(tmp) / "join.sqdb", page_rows=32) as conn:
                for db in (conn, lite):
                    for sql in SCHEMA:
                        db.execute(sql)
                for table, rows in (("a", a), ("b", b), ("c", c)):
                    # The last rows stay in the buffer.
                    conn.bulk_insert(table, rows[:-3])
                    marks = ", ".join("?" * len(rows[0]))
                    conn.cursor().executemany(f"INSERT INTO {table} VALUES ({marks})", rows[-3:])
                    lite.executemany(f"INSERT INTO {table} VALUES ({marks})", rows)
                for db in (conn, lite):
                    db.execute("DELETE FROM a WHERE id BETWEEN 32 AND 63")
                    db.execute("UPDATE b SET v = 'new' WHERE id = 12")
                for join in JOINS:
                    queries = [(item, "") for item in ITEMS]
                    queries += [(f"{g}, COUNT(*), SUM(b.id), MAX(a.pad)", f" GROUP BY {g}") for g in GROUPS]
                    for item, group in queries:
                        for where in FILTERS:
                            sql = f"SELECT {item} FROM {join}{where}{group}"
                            got, want = conn.execute(sql).fetchall(), lite.execute(sql).fetchall()
                            self.assertEqual(sorted(map(repr, got)), sorted(map(repr, want)), sql)


if __name__ == "__main__":
    unittest.main()
