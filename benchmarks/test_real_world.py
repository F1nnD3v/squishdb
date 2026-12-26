"""
Tests for real_world.py, its presets and fixtures, and the pages that update_charts.py makes from its reports.

    python3 benchmarks/test_real_world.py

They need target/release/squishdb, pyarrow and duckdb. The TPC-H test downloads DuckDB's tpch extension.
"""

import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from unittest import mock

import latency
import update_charts
from compare_sqlite import SQUISH_BIN
from real_presets import PRESETS, TPCH_QUERIES, clickbench_queries, days, dialect
from result_check import ResultMismatch, verify_result

READY = os.path.exists(SQUISH_BIN) and all(importlib.util.find_spec(m) for m in ("pyarrow", "duckdb"))
if READY:
    import duckdb

    import real_fixtures
    import real_world


class PresetTests(unittest.TestCase):
    def test_dialects_keep_the_meaning(self):
        sql = "SELECT BUCKET(ts, 60), a // 2 FROM t WHERE b LIKE 'x%'"
        self.assertEqual(dialect(sql, "sqlite"), "SELECT (ts / 60 * 60), a / 2 FROM t WHERE b LIKE 'x%'")
        self.assertEqual(dialect(sql, "duckdb"), "SELECT (ts // 60 * 60), a // 2 FROM t WHERE b ILIKE 'x%'")
        self.assertEqual(dialect(sql, "duckdb"), dialect(sql, "parquet"))
        self.assertEqual(dialect(sql, "squishdb"), "SELECT TIME_BUCKET(60, ts), a / 2 FROM t WHERE b LIKE 'x%'")

    def test_clickbench_rewrites_are_disclosed(self):
        # Invented queries with the shapes that need a change, because the real ones are not in this repository.
        q = clickbench_queries("SELECT a FROM t;\n"
                               "SELECT a, COUNT(*) FROM t WHERE d >= '2013-07-01' GROUP BY a ORDER BY COUNT(*) DESC LIMIT 5;\n"
                               "SELECT a, b FROM t GROUP BY a, b LIMIT 10;\n"
                               "SELECT AVG(STRLEN(a)) FROM t WHERE a LIKE '%x%';\n")
        self.assertEqual((q[0].sql, q[0].rewrites, q[0].kind), ("SELECT a FROM t", [], "full scan"))
        self.assertIn("d >= 15887 GROUP BY a ORDER BY COUNT(*) DESC, a LIMIT 5", q[1].sql)
        self.assertEqual(len(q[1].rewrites), 2)
        self.assertTrue(q[2].sql.endswith("GROUP BY a, b ORDER BY a, b LIMIT 10"))
        self.assertEqual((q[3].unsupported, q[3].rewrites), ("no STRLEN function", ["LIKE ignores case"]))
        self.assertTrue(all(x.source.endswith(f"line {n}") for n, x in enumerate(q, 1)))

    def test_every_tpch_query_is_run_or_listed_as_unsupported(self):
        self.assertEqual([q.name for q in TPCH_QUERIES], [f"Q{n}" for n in range(1, 23)])
        self.assertEqual(sum(not q.unsupported for q in TPCH_QUERIES), 11)

    def test_real_and_generated_data_are_labelled_and_pinned(self):
        self.assertEqual({p: c["data_kind"] for p, c in PRESETS.items()},
                         {"flights": "real", "nyc-taxi": "real", "ticks": "local", "clickbench": "real",
                          "tpch": "generated", "gharchive": "real"})
        for preset, cfg in PRESETS.items():
            self.assertTrue(cfg["licence"] and cfg["selection"] and cfg["schema_mapping"], preset)
            self.assertTrue(all(len(s["sha256"]) == 64 for s in cfg["sources"]), preset)
            self.assertEqual(bool(cfg["sources"]), cfg["data_kind"] == "real", preset)


class ResultTests(unittest.TestCase):
    def check(self, expected, actual, ordered=False, approx=()):
        verify_result("q", ["k", "v"], expected, actual, ordered=ordered, approx=approx, engine="duckdb")

    def test_unordered_results_compare_as_multisets(self):
        self.check([(None, 1), ("a", 2), ("a", 2)], [("a", 2), (None, 1), ("a", 2)])
        self.check([("a", 0.3), ("b", 1.0)], [("b", 1.0), ("a", 0.1 + 0.2)], approx=["v"])
        for actual in ([("a", 2)], [("a", 2), ("a", 3)], [("a", 2), ("a", 2), ("a", 2)], [("a", 2), ("a", 2.0)]):
            with self.subTest(actual=actual), self.assertRaisesRegex(ResultMismatch, "duckdb="):
                self.check([("a", 2), ("a", 2)], actual)

    def test_ordered_results_compare_by_position(self):
        with self.assertRaises(ResultMismatch):
            self.check([("a", 1), ("b", 1)], [("b", 1), ("a", 1)], ordered=True)


class ChartTests(unittest.TestCase):
    def test_queries_without_some_times_keep_their_notes_inside_the_chart(self):
        """The times are fixed, so the positions do not depend on the machine."""
        def query(name, **times):
            return {"name": name, "kind": "filter",
                    "status": {e: "verified" if e in times else "out of memory" for e in ("squishdb", "sqlite", "duckdb")},
                    "latency": {"engines": {e: {"warm_query_ms": latency.series([ms])} for e, ms in times.items()}}}

        # The first query puts the 1x line close to the right end of the plot.
        queries = [query("lost", squishdb=50.0, sqlite=0.05, duckdb=0.05), query("no SquishDB", sqlite=1.0, duckdb=1.0),
                   query("only SquishDB", squishdb=1.0), query("only SQLite", sqlite=1.0), query("only DuckDB", duckdb=1.0),
                   query("no SQLite", squishdb=1.0, duckdb=0.5), query("no DuckDB", squishdb=1.0, sqlite=0.5),
                   query("none")]
        report = {"run": {"commit": "0123456789abcdef"}, "queries": queries,
                  "dataset": {"data_kind": "real", "tables": [{"rows": 1}]}}
        with tempfile.TemporaryDirectory() as out, mock.patch.object(update_charts, "CHARTS_DIR", out):
            update_charts.generate_real_svg({"flights": (None, report)})
            root = ET.parse(os.path.join(out, "real-workloads.svg")).getroot()
        svg = "{http://www.w3.org/2000/svg}"
        rows = root.findall(f"{svg}g")
        self.assertEqual(len(rows), len(queries))
        for q, row in zip(queries, rows):
            marks = [t for t in ("circle", "path") if row.find(svg + t) is not None]
            times = q["latency"]["engines"]
            self.assertEqual(marks, [t for t, e in (("circle", "sqlite"), ("path", "duckdb"))
                                     if e in times and "squishdb" in times], q["name"])
            note = row.findall(f"{svg}text")[1]
            self.assertGreaterEqual(float(note.get("x")), 516, q["name"])
            if len(times) > 1:
                self.assertLessEqual(float(note.get("x")) + 5.6 * len(note.text), 760, q["name"])
        text = " ".join(root.itertext())
        # Nobody wins the query that no engine finished.
        self.assertIn("SquishDB is faster on 2 queries, SQLite on 4", text)
        self.assertIn("SquishDB is faster on 2 queries, DuckDB on 4", text)


@unittest.skipUnless(READY, "needs target/release/squishdb, pyarrow and duckdb")
class RealWorldTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)
        self.out = self.dir / "report.json"

    def run_fixture(self, preset):
        with contextlib.redirect_stdout(io.StringIO()):
            real_world.main(["--preset", preset, "--fixture", "--out", str(self.out)])
        return json.loads(self.out.read_text(encoding="utf-8"))

    def assert_run_fails(self, message, error=ValueError, preset="ticks"):
        self.out.write_text("report of an earlier run", encoding="utf-8")
        with self.assertRaisesRegex(error, message):
            self.run_fixture(preset)
        self.assertFalse(self.out.exists())

    def test_fixtures_are_deterministic(self):
        for preset in real_fixtures.FIXTURES:
            digests = set()
            for name in ("a", "b"):
                (self.dir / preset / name).mkdir(parents=True)
                digests.add(real_world.file_record(real_fixtures.write_fixture(preset, self.dir / preset / name))["sha256"])
            self.assertEqual(len(digests), 1, preset)

    def test_report_is_complete_and_publishable_only_from_a_full_run(self):
        report = self.run_fixture("flights")
        latency.check_series(report)
        self.assertEqual((report["run"]["mode"], report["dataset"]["data_kind"]), ("fixture", "generated"))
        self.assertEqual(report["dataset"]["tables"][0]["rows"], real_fixtures.ROWS)
        for engine in real_world.ENGINES:
            self.assertGreater(report["sizes_bytes"][engine], 0)
            self.assertGreater(report["load"][engine]["load_ms"]["summary"]["median"], 0)
        # On Linux this would include the memory of the test process if it started the import itself.
        self.assertLess(report["load"]["squishdb"]["peak_rss_bytes"]["summary"]["max"], 64 * 2**20)
        self.assertEqual({q["kind"] for q in report["queries"]}, {"full scan", "filter", "grouped aggregate", "time bucket"})
        for q in report["queries"]:
            self.assertEqual(q["status"], dict.fromkeys(real_world.ENGINES, "verified"))
            for record in q["latency"]["engines"].values():
                self.assertGreater(record["peak_rss_bytes"]["summary"]["max"], 0)
        # Three engines per query against SQLite, and the stored rows.
        self.assertEqual(len(report["checks"]), 3 * len(report["queries"]) + 1)

        # A published report has a download, and may have losses, timeouts and unsupported queries.
        report["dataset"].update(data_kind="real", sources=[{
            "url": "https://example.com/f", "published": "2020-01-01", "downloaded": "2026-01-01", "bytes": 1, "sha256": "ab"}])
        lost, slow, big, *_ = report["queries"]
        del big["latency"]["engines"]["squishdb"]
        big["status"]["squishdb"] = "out of memory"
        for record, ms in zip((lost["latency"]["engines"][e] for e in ("squishdb", "sqlite")), (50.0, 0.5)):
            record["warm_query_ms"] = latency.series([ms])
        del slow["latency"]["engines"]["squishdb"]
        slow["status"]["squishdb"] = "timeout"
        report["queries"] = [lost, slow, big, {"name": "Q9", "kind": "join", "status": {"squishdb": "unsupported"},
                                          "missing": "no EXISTS", "error": "SQL error: a | b"}]
        published = self.dir / "published"
        published.mkdir()
        name = self.dir / update_charts.real_report_name("flights")

        def load(mode, changed=False):
            r = copy.deepcopy(report)
            r["run"].update(mode=mode, uncommitted_changes=changed)
            name.write_text(json.dumps(r), encoding="utf-8")
            with mock.patch.object(update_charts, "PUBLISHED_DIR", str(published)):
                return update_charts.load_real_reports(str(self.dir))

        with self.assertRaisesRegex(ValueError, "only a full run"):
            load("fixture")
        with mock.patch.dict(report["dataset"], data_kind="local"), \
                self.assertRaisesRegex(ValueError, "data that readers can get"):
            load("full")
        with self.assertRaisesRegex(ValueError, "uncommitted changes"):
            load("full", changed=True)
        reports = load("full")
        block, page = update_charts.real_table(reports), update_charts.real_page(reports)
        commit = report["run"]["commit"]
        for text in (block, page):
            self.assertIn(f"/tree/{commit}", text)
            self.assertIn("real_flights_results.json", text)
        self.assertIn("python3 benchmarks/real_world.py --preset flights\n", page)
        self.assertIn("| real | 5,000 |", block)
        self.assertIn("| 0 of 3 |", block)
        with mock.patch.object(update_charts, "CHARTS_DIR", str(self.dir)):
            update_charts.generate_real_svg(reports)
        svg = (self.dir / "real-workloads.svg").read_text(encoding="utf-8")
        ET.fromstring(svg)
        self.assertIn("SquishDB is faster on 0 queries, SQLite on 3", svg)
        self.assertIn("SquishDB: timeout", svg)
        self.assertIn("SquishDB cannot run 1: Q9", svg)
        self.assertIn(f"Measured at commit {commit[:7]}", svg)
        self.assertRegex(page, r"\| full scan aggregate \| full scan \| .*\| 50\.00 \| [\d,]+ MiB \|")
        self.assertIn("| timeout after 120 s | n/a |", page)
        self.assertIn("| out of memory | n/a |", page)
        self.assertIn("| Q9 | no EXISTS | `SQL error: a \\| b` |", page)

    def patched_results(self, change):
        real = real_world.run_worker

        def run(task, **job):
            got = real(task, **job)
            if task == "result" and job["engine"] == "squishdb" and "COUNT(*), AVG" in job["sql"]:
                change(got)
            return got
        return mock.patch.object(real_world, "run_worker", run)

    def test_a_wrong_result_fails_the_run(self):
        def change(got):
            got["rows"][0][0] += 1
        with self.patched_results(change):
            self.assert_run_fails(r"full scan aggregate(.|\n)*COUNT\(\*\)(.|\n)*squishdb=5001", ResultMismatch)

    def test_an_undeclared_error_is_not_reported_as_unsupported(self):
        with self.patched_results(lambda got: got.update(error="SQL error: no such thing")):
            self.assert_run_fails("full scan aggregate failed in squishdb: SQL error: no such thing")

    def test_running_out_of_memory_is_reported_and_other_crashes_fail_the_run(self):
        real = real_world.run_worker
        crash = "exit code 3221226505:\nmemory allocation of 1342177280 bytes failed"

        def run(task, **job):
            if task == "result" and job["engine"] == "squishdb" and "COUNT(*), AVG" in job["sql"]:
                raise RuntimeError(f"result worker for squishdb failed with {crash}")
            return real(task, **job)
        with mock.patch.object(real_world, "run_worker", run):
            query = self.run_fixture("ticks")["queries"][0]
            self.assertEqual((query["status"]["squishdb"], query["status"]["duckdb"]), ("out of memory", "verified"))
            self.assertNotIn("squishdb", query["latency"]["engines"])
            crash = "exit code 1:\npanicked"
            with self.assertRaisesRegex(RuntimeError, "panicked"):
                self.run_fixture("ticks")

    def test_changed_stored_rows_fail_the_run(self):
        real = real_world.write_stream

        def write_stream(table, path):
            real(table, path)
            table["rows_sha256"] = "0" * 64
        with mock.patch.object(real_world, "write_stream", write_stream):
            self.assert_run_fails("does not return the loaded rows")

    def test_unsupported_queries_are_separate_and_must_still_fail(self):
        path = self.dir / "t.sqdb"
        subprocess.run([SQUISH_BIN, str(path), "-c", "CREATE TABLE t (a INTEGER);"], check=True, stdout=subprocess.DEVNULL)
        paths = dict.fromkeys(real_world.ENGINES, str(path))
        query = real_world.TPCH_QUERIES[1]
        checks = []
        record = real_world.run_query(query, paths, real_world.SMALL_RUN, 60, checks)
        self.assertEqual((record["status"], record["missing"]), ({"squishdb": "unsupported"}, "no scalar subqueries"))
        self.assertNotIn("latency", record)
        self.assertTrue(record["error"].startswith("SQL error: "), record["error"])
        self.assertEqual(checks, [])
        works = copy.copy(query)
        works.sql = "SELECT COUNT(*) FROM t"
        with self.assertRaisesRegex(ValueError, "SquishDB now runs this SQL"):
            real_world.run_query(works, paths, real_world.SMALL_RUN, 60, checks)

    def test_a_changed_download_is_rejected(self):
        (self.dir / "x.csv").write_bytes(b"changed")
        with self.assertRaisesRegex(ValueError, "expected 00"):
            real_world.fetch({"url": "https://example.com/x.csv", "sha256": "0" * 64}, self.dir)

    def test_an_incomplete_download_is_rejected(self):
        response = mock.MagicMock()
        response.__enter__.return_value = response
        response.read.side_effect = [b"half", b""]
        response.headers = {"Content-Length": "8"}
        with mock.patch.object(real_world.urllib.request, "urlopen", return_value=response), \
                contextlib.redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "incomplete"):
            real_world.fetch({"url": "https://example.com/y.csv"}, self.dir)
        self.assertFalse((self.dir / "y.csv").exists())

    def test_a_busy_server_is_asked_again(self):
        def error(code):
            return real_world.urllib.error.HTTPError("https://example.com/z.csv", code, "error", {}, None)

        response = mock.MagicMock()
        response.__enter__.return_value = response
        response.read.side_effect = [b"rows", b""]
        response.headers = {}
        source = {"url": "https://example.com/z.csv", "sha256": hashlib.sha256(b"rows").hexdigest()}
        busy = [error(503)] * (len(real_world.RETRY_PAUSES) + 1)
        with mock.patch.object(real_world.time, "sleep") as sleep, contextlib.redirect_stdout(io.StringIO()):
            for answers, pauses in [(busy, len(real_world.RETRY_PAUSES)), ([error(404)], 0)]:
                sleep.reset_mock()
                with mock.patch.object(real_world.urllib.request, "urlopen", side_effect=answers), \
                        self.assertRaises(real_world.urllib.error.HTTPError):
                    real_world.fetch(source, self.dir)
                self.assertEqual(sleep.call_count, pauses)
            answers = [error(503), real_world.urllib.error.URLError("reset"), response]
            with mock.patch.object(real_world.urllib.request, "urlopen", side_effect=answers):
                path, _ = real_world.fetch(source, self.dir)
        self.assertEqual(path.read_bytes(), b"rows")

    def test_timestamps_must_convert_exactly(self):
        table = real_world.pa.table({"t": real_world.pa.array([1_500], real_world.pa.timestamp("ms"))})
        self.assertEqual(real_world.normalize(table, "t", unit="ms")["ts"].to_pylist(), [1_500])
        with self.assertRaisesRegex(ValueError, "digits below 1 s"):
            real_world.normalize(table, "t", unit="s")

    def test_tpch_rewrites_return_the_results_of_the_original_queries(self):
        extensions = real_world.BENCH_DIR / "data" / "duckdb_extensions"
        conn = duckdb.connect(config={"extension_directory": str(extensions)})
        self.addCleanup(conn.close)
        try:
            conn.execute("INSTALL tpch")
            conn.execute("LOAD tpch")
        except duckdb.Error as exc:
            self.skipTest(f"no tpch extension: {exc}")
        conn.execute("CALL dbgen(sf = 0.01)")
        original = dict(conn.execute("SELECT query_nr, query FROM tpch_queries()").fetchall())
        expected = {q.name: conn.execute(original[int(q.name[1:])]).fetchall() for q in TPCH_QUERIES if not q.unsupported}
        for (name,) in conn.execute("SHOW TABLES").fetchall():
            normalized = real_world.normalize(conn.sql(f"SELECT * FROM {name}").to_arrow_table())
            conn.execute(f"DROP TABLE {name}")
            conn.register("normalized", normalized)
            conn.execute(f"CREATE TABLE {name} AS SELECT * FROM normalized")
            conn.unregister("normalized")

        def plain(x):
            return days(x.isoformat()) if hasattr(x, "isoformat") else float(x) if hasattr(x, "as_tuple") else x

        for q in TPCH_QUERIES:
            if not q.unsupported:
                with self.subTest(query=q.name):
                    got = conn.execute(dialect(q.sql, "duckdb")).fetchall()
                    self.assertEqual(len(got), len(expected[q.name]))
                    for a, b in zip(got, expected[q.name]):
                        for x, y in zip(a, map(plain, b)):
                            self.assertAlmostEqual(x, y, delta=1e-9 * abs(y)) if isinstance(y, float) else self.assertEqual(x, y)


if __name__ == "__main__":
    unittest.main()
