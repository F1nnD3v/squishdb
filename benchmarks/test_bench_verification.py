"""
Checks that bench_v2.py rejects wrong SquishDB results.

Each end-to-end case runs bench_v2.main() in a child process under `python -O`, with one
fault injected into the SquishDB side. Row counts stay equal to SQLite in every case.
Needs `cargo build --release` and pyarrow.
"""

import os
import subprocess
import sys
import tempfile
import unittest

BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH_DIR)

from result_check import ResultMismatch, require_verified, verify_descending, verify_rows  # noqa: E402

# Skips the clustering benchmark and redirects v2_results.json to a temporary directory.
DRIVER = """
import os, sys
import bench_v2, verify_real_dataset
bench_v2.run_clustering_bench = lambda: []
bench_v2.__file__ = os.path.join(sys.argv[1], "bench_v2.py")
real_pack = bench_v2.pack_stream
real_query = verify_real_dataset.RpcClient.query

def corrupt_rows(target, change):
    def pack(table, cols, rows):
        return real_pack(table, cols, change(list(rows)) if table == target else rows)
    bench_v2.pack_stream = pack

{fault}
bench_v2.main()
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
            return proc, os.path.exists(os.path.join(tmp, "v2_results.json"))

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
        require_verified({"verified": True})
        with self.assertRaises(SystemExit):
            require_verified({"analytics": {}})


if __name__ == "__main__":
    unittest.main()
