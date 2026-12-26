"""
Tests for the statistics and process measurements in latency.py, a smoke run of bench_v2.py, and
the output of update_charts.py from a fixed report.

Needs `cargo build --release` and pyarrow.
"""

import copy
import json
import os
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

BENCH_DIR = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, BENCH_DIR)

import latency  # noqa: E402
import update_charts  # noqa: E402

SMOKE_RUN = """
import os, sys
import bench_v2
bench_v2.__file__ = os.path.join(sys.argv[1], "bench_v2.py")
bench_v2.main(["--smoke"])
"""


class Statistics(unittest.TestCase):
    def test_percentiles_of_a_known_sample(self):
        # Type 7 places quantile q of 0..1000 at exactly 1000 * q. The input order must not matter.
        samples = [float((i * 10) % 1001) for i in range(1001)]
        self.assertEqual(
            latency.summarize(samples),
            {"n": 1001, "min": 0.0, "median": 500.0, "p95": 950.0, "p99": 990.0, "max": 1000.0},
        )
        # It interpolates between neighbours: position 0.95 * 199 = 189.05 of 0..199.
        self.assertAlmostEqual(latency.summarize(list(range(200)))["p95"], 189.05)
        self.assertEqual(latency.summarize([4.0, 1.0])["median"], 2.5)

    def test_short_runs_have_no_tail_percentiles(self):
        for n, p95, p99 in ((1, False, False), (199, False, False), (200, True, False),
                            (999, True, False), (1000, True, True)):
            with self.subTest(n=n):
                s = latency.summarize([1.0] * n)
                self.assertEqual((s["p95"] is not None, s["p99"] is not None), (p95, p99))
                self.assertEqual((s["n"], s["median"]), (n, 1.0))

    def test_missing_and_invalid_samples(self):
        self.assertEqual(
            latency.summarize([]), {"n": 0, "min": None, "median": None, "p95": None, "p99": None, "max": None}
        )
        for bad in (None, float("nan"), float("inf"), -1.0, "1", True):
            with self.subTest(bad=bad), self.assertRaisesRegex(ValueError, "Invalid sample"):
                latency.summarize([1.0, bad])
        with self.assertRaisesRegex(ValueError, "report.a.0 has no samples"):
            latency.check_series({"a": [latency.series([])]})
        edited = latency.series([1.0, 2.0, 3.0])
        latency.check_series({"a": edited})
        edited["summary"]["median"] = 1.0
        with self.assertRaisesRegex(ValueError, "does not match the raw samples"):
            latency.check_series({"a": edited})


class Measurement(unittest.TestCase):
    def test_times_are_milliseconds_and_split_at_execute(self):
        clock = iter([0, 1_500_000, 2_000_000, 10_000_000, 10_000_100, 10_250_000])
        with mock.patch.object(latency.time, "perf_counter_ns", lambda: next(clock)):
            total, executed, rows = latency.time_queries(lambda sql: sql, list, ["ab", "c"])
        self.assertEqual((total, executed, rows), ([2.0, 0.25], [1.5, 0.0001], 3))

    def test_peak_rss_is_in_bytes(self):
        code = "import latency; a = latency.own_peak_rss(); b = b'x' * 2**26; print(latency.own_peak_rss() - a)"
        out = subprocess.run([sys.executable, "-c", code], cwd=BENCH_DIR, capture_output=True, text=True, check=True)
        self.assertTrue(2**25 < int(out.stdout) < 2**27, out.stdout)

    def test_rounds_alternate_the_engine_order(self):
        self.assertEqual(latency.alternate(("a", "b"), 3), [["a", "b"], ["b", "a"], ["a", "b"]])

    def test_smoke_report_has_every_measurement_and_no_tail_percentiles(self):
        with tempfile.TemporaryDirectory(prefix="sq_smoke_test_") as tmp:
            proc = subprocess.run([sys.executable, "-c", SMOKE_RUN, tmp], cwd=BENCH_DIR, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(os.listdir(tmp), ["smoke_results.json"])
            with open(os.path.join(tmp, "smoke_results.json"), encoding="utf-8") as f:
                report = json.load(f)
        latency.check_series(report)
        self.assertEqual(report["run"]["mode"], "smoke")
        self.assertFalse(report["run"]["cache_conditions"]["cold_os_cache"]["measured"])
        self.assertEqual(len(report["clustering"]), 3)
        for section in ("analytics", "point_lookups"):
            for engine in report[section]["latency"]["engines"].values():
                s = engine["warm_query_ms"]["summary"]
                self.assertEqual((s["p95"], s["p99"]), (None, None))
                self.assertEqual(s["n"], sum(report[section]["latency"]["samples_per_round"]))
                self.assertEqual(engine["peak_rss_bytes"]["summary"]["n"], 2)
        for engine in report["ingest"]["engines"].values():
            for field in ("rows_per_s", "commit_ms", "checkpoint_ms", "file_bytes", "wal_bytes", "peak_rss_bytes"):
                self.assertGreater(engine[field]["summary"]["min"], 0, field)


def case(label):
    record = {"label": label, "rows": 100_000, "cluster_by": "k,ts", "squish_profile": "balanced",
              "parquet_options": {}, "sqlite_bytes": 8 * 2**20}
    for engine, size in (("parquet", 2 * 2**20), ("squish", 2**20)):
        for order in ("original", "clustered"):
            record[f"{engine}_{order}_bytes"] = size
            record[f"{engine}_{order}_ms"] = latency.series([1.0, 90.0, 12.0])
    return record


def engines(n, **ms):
    """`n` equal samples per engine of the given time in milliseconds."""
    return {"latency": {"engines": {name: {
        "warm_query_ms": latency.series([t] * n),
        "open_and_first_query_ms": latency.series([t * 10] * 3),
        "peak_rss_bytes": latency.series([3 * 2**20] * 3),
    } for name, t in ms.items()}}}


RUN = {"mode": "full", "commit": "0123456789abcdef", "os": "TestOS 1", "sizes": {"load_runs": 3},
       "hardware": {"cpu": "Test CPU", "logical_cores": 4, "ram_bytes": 8 * 2**30}}
V2 = {
    "verified": True,
    "run": RUN,
    "clustering": [case("Multi-Device IoT (150k)"), case("JSON Logs (80k)"), case("E-Commerce (100k)")],
    "point_lookups": {
        "sqlite_with_idx_bytes": 4 * 2**20, "squish_idx_bytes": 2 * 2**20,
        "sqlite_idx_overhead_bytes": 2048 * 1024, "squish_idx_overhead_bytes": 1024 * 1024,
        **engines(1000, sqlite_idx=0.05, squish_idx=0.1),
    },
    "analytics": engines(200, sqlite=4.0, squish=2.0),
}
INDUSTRY = {"workloads": [
    {"label": "Random Blobs", "sqlite": 9 * 2**20, "parquet_zstd9": 8 * 2**20, "squish_balanced": 2000 * 4097}
]}
THROUGHPUT = {"run": RUN, "samples": {}}
for _field in ("single_row_fsync_rps", "single_row_buffered_rps", "batched_1k_fsync_rps", "bulk_pax_checkpoint_rps"):
    THROUGHPUT["samples"][_field] = [1, 9999, 1234]
    THROUGHPUT[_field] = 1234


class Publication(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(prefix="sq_publish_test_")
        self.addCleanup(tmp.cleanup)
        self.dir = tmp.name
        self.published = os.path.join(self.dir, "published")

    def render(self, v2=V2, throughput=THROUGHPUT, argv=()):
        """Run update_charts.py on a copy of the real README. Returns the README and the speed chart."""
        for name, report in zip(update_charts.REPORTS, (v2, INDUSTRY, throughput)):
            with open(os.path.join(self.dir, name), "w", encoding="utf-8") as f:
                json.dump(report, f)
        readme = os.path.join(self.dir, "README.md")
        with open(update_charts.README_PATH, encoding="utf-8") as src, open(readme, "w", encoding="utf-8") as dst:
            dst.write(src.read())
        with mock.patch.multiple(update_charts, BENCH_DIR=self.dir, CHARTS_DIR=self.dir, README_PATH=readme,
                                 PUBLISHED_DIR=self.published):
            update_charts.main(["--reports", self.dir, *argv])
        with open(readme, encoding="utf-8") as f, \
                open(os.path.join(self.dir, "speed-comparison.svg"), encoding="utf-8") as g:
            return f.read(), g.read()

    def test_readme_and_chart_come_from_the_report(self):
        text, svg = self.render()
        for line in (
            "| GROUP BY + SUM/AVG/COUNT, median (100k rows) | 4.00 ms, 8.00 MB | n/a | 2.00 ms, 1.00 MB "
            "| 2.00x faster, 8.00x smaller |",
            "| UUID lookup, median (40k rows, B-tree) | 0.050 ms, 4.00 MB | n/a | 0.100 ms, 2.00 MB "
            "| 2.00x slower, 2.00x smaller |",
            "| UUID B-tree index disk overhead (40k rows) | +2,048 KB | n/a | +1,024 KB | 2.00x smaller B-tree index |",
            "| Random 4 KB blobs (incompressible) | 9.00 MB | 8.00 MB | 7.81 MB | +1.00 B/row overhead |",
            "| UUID lookup (40k rows, B-tree) | SquishDB | 1,000 | 0.100 ms | 0.100 ms | 0.100 ms | 1.00 ms | 3.0 MiB |",
            # 200 samples support p95 and not p99.
            "| SQLite C | 200 | 4.00 ms | 4.00 ms | n/a | 40.00 ms | 3.0 MiB |",
            "Measured on Test CPU, 4 logical cores, 8 GiB RAM, TestOS 1.",
            "| JSON Logs (80k) | 12 ms | 12 ms | 12 ms | 12 ms |",
            "Medians of 3 runs in release mode on Test CPU",
            "(fsync per row) measured 1,234 rows/sec.",
        ):
            self.assertIn(line, text)
        self.assertIn("2.00 ms (2.00x faster)", svg)
        self.assertIn("0.100 ms (2.00x slower)", svg)
        self.assertIn("Measured at commit 0123456.", svg)

    def test_published_reports_render_the_same_results(self):
        first = self.render()
        self.assertEqual(sorted(os.listdir(self.published)), sorted(update_charts.REPORTS))
        self.assertEqual(self.render(argv=["--reports", self.published]), first)

    def test_smoke_runs_and_edited_timings_are_rejected(self):
        with self.assertRaisesRegex(SystemExit, "without --smoke"):
            self.render(v2={**V2, "run": {**RUN, "mode": "smoke"}})
        edited = copy.deepcopy(V2)
        edited["analytics"]["latency"]["engines"]["squish"]["warm_query_ms"]["summary"]["median"] = 1.0
        with self.assertRaisesRegex(ValueError, "does not match the raw samples"):
            self.render(v2=edited)
        with self.assertRaisesRegex(ValueError, "is not the median of its samples"):
            self.render(throughput={**THROUGHPUT, "single_row_fsync_rps": 9999})
        self.assertFalse(os.path.exists(self.published))


if __name__ == "__main__":
    unittest.main()
