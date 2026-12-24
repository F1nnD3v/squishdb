"""
Checks that bench_v2.py rejects wrong SquishDB results.

Each end-to-end case runs a bench_v2.py smoke run in a child process under `python -O`, with one
fault injected into the SquishDB side. Row counts stay equal to SQLite in every case.
Needs `cargo build --release` and pyarrow.
"""

import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH_DIR)

import bench_v2  # noqa: E402
from compare_sqlite import COL_INT, COL_REAL, COL_TEXT  # noqa: E402
from result_check import ROW_ORDER_FIELDS, ResultMismatch, require_verified, verify_descending, verify_rows  # noqa: E402

# Skips the clustering benchmark and redirects smoke_results.json to a temporary directory.
DRIVER = """
import os, sys
import bench_v2, verify_real_dataset
bench_v2.run_clustering_bench = lambda size: []
bench_v2.__file__ = os.path.join(sys.argv[1], "bench_v2.py")
real_pack = bench_v2.pack_stream
real_query = verify_real_dataset.RpcClient.query

def corrupt_rows(target, change):
    def pack(table, cols, rows):
        return real_pack(table, cols, change(list(rows)) if table == target else rows)
    bench_v2.pack_stream = pack

{fault}
bench_v2.main(["--smoke"])
"""

WRONG_SUM = """
def change(rows):
    i = next(i for i, r in enumerate(rows) if r[5] == "completed")
    rows[i] = rows[i][:7] + (rows[i][7] + 1000.0,) + rows[i][8:]
    return rows
corrupt_rows("orders", change)
"""

SWAPPED_LOOKUPS = """
def change(rows):
    for i in range(0, len(rows), 2):
        a, b = rows[i], rows[i + 1]
        rows[i], rows[i + 1] = (a[0], b[1]) + a[2:], (b[0], a[1]) + b[2:]
    return rows
corrupt_rows("mixed", change)
"""

MISSING_AND_DUPLICATED_GROUP = """
def query(self, sql, params=None):
    cols, rows = real_query(self, sql, params)
    if "GROUP BY" in sql:
        rows[1] = rows[0]
    return cols, rows
verify_real_dataset.RpcClient.query = query
"""


class BenchV2RejectsWrongResults(unittest.TestCase):
    def run_bench(self, fault):
        with tempfile.TemporaryDirectory(prefix="sq_verify_test_") as tmp:
            proc = subprocess.run(
                [sys.executable, "-O", "-c", DRIVER.format(fault=fault), tmp],
                cwd=BENCH_DIR,
                capture_output=True,
                text=True,
            )
            return proc, os.path.exists(os.path.join(tmp, "smoke_results.json"))

    def assert_rejected(self, fault, *diagnostics):
        proc, wrote_results = self.run_bench(fault)
        self.assertNotEqual(proc.returncode, 0, f"wrong result accepted:\n{proc.stdout}")
        self.assertFalse(wrote_results)
        for text in diagnostics:
            self.assertIn(text, proc.stderr)

    def test_correct_results_pass(self):
        proc, wrote_results = self.run_bench("")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(wrote_results)

    def test_wrong_sum(self):
        self.assert_rejected(WRONG_SUM, "GROUP BY country", "column 'revenue'", "SQLite=", "SquishDB=")

    def test_swapped_lookups(self):
        self.assert_rejected(SWAPPED_LOOKUPS, "WHERE uuid", "key ", "column 'id'")

    def test_missing_and_duplicated_group(self):
        self.assert_rejected(MISSING_AND_DUPLICATED_GROUP, "GROUP BY country", "duplicate key")


COLS = ["country", "orders", "revenue"]


class ResultCheck(unittest.TestCase):
    def verify(self, sqlite_rows, squish_rows):
        verify_rows("Q", COLS, "country", sqlite_rows, squish_rows, approx=("revenue",))

    def test_nulls_and_float_rounding_match_in_any_row_order(self):
        self.verify(
            [(None, 1, None), ("US", 3, 0.1 + 0.2), ("DE", 2, 0.0)],
            [("DE", 2, 0.0), ("US", 3, 0.3), (None, 1, None)],
        )

    def test_diagnostic_names_query_key_column_and_values(self):
        with self.assertRaises(ResultMismatch) as cm:
            self.verify([("US", 3, 1.5)], [("US", 3, 2.5)])
        self.assertEqual(
            str(cm.exception), "Q\n  key country='US' column 'revenue': SQLite=1.5 SquishDB=2.5"
        )

    def test_mismatches(self):
        base = [("US", 10**12, 1.5), ("DE", 2, None)]
        cases = {
            "integer off by one": [("US", 10**12 + 1, 1.5), base[1]],
            "integer as float": [("US", 1e12, 1.5), base[1]],
            "NULL became zero": [base[0], ("DE", 2, 0.0)],
            "value became NULL": [("US", 10**12, None), base[1]],
            "float outside tolerance": [("US", 10**12, 1.50001), base[1]],
            "missing key": [base[0]],
            "unexpected key": base + [("FR", 1, 1.0)],
            "duplicate key": [base[0], base[0]],
            "missing column": [("US", 10**12), base[1]],
        }
        for name, rows in cases.items():
            with self.subTest(name), self.assertRaises(ResultMismatch):
                self.verify(base, rows)

    def test_float_outside_approx_columns_must_be_equal(self):
        with self.assertRaises(ResultMismatch):
            verify_rows("Q", COLS, "country", [("US", 3, 0.1 + 0.2)], [("US", 3, 0.3)])

    def test_order_by_allows_ties_and_rejects_inversions(self):
        a, b, c, n = ("US", 1, 9.0), ("DE", 1, 5.0), ("FR", 1, 5.0), ("NL", 1, None)
        verify_descending("Q", COLS, "revenue", [a, b, c, n])
        verify_descending("Q", COLS, "revenue", [a, c, b, n])
        for rows in ([b, a], [n, a]):
            with self.subTest(rows=rows), self.assertRaises(ResultMismatch):
                verify_descending("Q", COLS, "revenue", rows)

    def test_only_verified_results_can_be_published(self):
        case = dict.fromkeys(ROW_ORDER_FIELDS, 1)
        labels = ("Multi-Device IoT (150k)", "JSON Logs (80k)", "E-Commerce (100k)")
        clustering = [{"label": label, **case} for label in labels]
        full = {"verified": True, "run": {"mode": "full"}}
        require_verified({**full, "clustering": clustering})
        rejected = [{**full, "verified": False, "clustering": clustering}, full]
        rejected += [{**full, "run": run, "clustering": clustering} for run in ({}, {"mode": "smoke"})]
        rejected += [{**full, "clustering": clustering[:i] + clustering[i + 1 :]} for i in range(3)]
        for field in ROW_ORDER_FIELDS:
            stale = {k: v for k, v in clustering[1].items() if k != field}
            rejected.append({**full, "clustering": [clustering[0], stale, clustering[2]]})
        for v2 in rejected:
            with self.subTest(v2=v2), self.assertRaises(SystemExit):
                require_verified(v2)


class RowOrder(unittest.TestCase):
    COLS = [
        ("id", COL_INT, True, True),
        ("city", COL_TEXT, False, False),
        ("ts", COL_INT, False, False),
        ("v", COL_REAL, False, False),
    ]
    # Duplicate keys, NULL keys, an empty string, non-ASCII text, a negative integer, and -0.0.
    ROWS = [
        (1, "b", 5, 1.5),
        (2, "\U0001f600", 1, -0.0),
        (3, "a", 5, None),
        (4, None, 9, 0.0),
        (5, "b", 5, 1.5),
        (6, "b", None, 2.0),
        (7, "", 1, 0.1),
        (8, None, 9, 0.0),
        (9, "\uffff", 1, 3.0),
        (10, "b", -5, 4.0),
        (11, None, None, 5.0),
        (12, "B", 0, 6.0),
    ]
    CLUSTERED_IDS = [11, 4, 8, 7, 12, 3, 6, 10, 1, 5, 9, 2]

    def compare(self):
        return bench_v2.compare_row_orders("fixture", "t", self.COLS, self.ROWS, "city,ts", 1)

    def test_all_four_files_hold_the_fixture_in_the_intended_order(self):
        arrow = bench_v2.rows_to_arrow_table(self.COLS, self.ROWS)
        clustered = bench_v2.arrow_rows(bench_v2.cluster_table(self.COLS, arrow, "city,ts"))
        self.assertEqual(clustered, [self.ROWS[i - 1] for i in self.CLUSTERED_IDS])
        result = self.compare()
        for field in ROW_ORDER_FIELDS:
            self.assertIn(field, result)

    def test_wrong_order_is_rejected(self):
        real = bench_v2.cluster_table

        def swap_duplicates(*args):
            return real(*args).take([0, 2, 1, *range(3, len(self.ROWS))])

        with mock.patch.object(bench_v2, "cluster_table", swap_duplicates):
            with self.assertRaisesRegex(ResultMismatch, "clustered SquishDB: row 1 "):
                self.compare()

    def test_changed_rows_are_rejected(self):
        negative_zero = [r[:3] + (0.0,) if r[0] == 2 else r for r in self.ROWS]
        for rows in (negative_zero, self.ROWS[:-1], self.ROWS[:-1] + self.ROWS[:1]):
            with self.subTest(rows=rows), self.assertRaises(ResultMismatch):
                bench_v2.verify_physical_rows("t", "t", self.COLS, self.ROWS, rows)


if __name__ == "__main__":
    unittest.main()
