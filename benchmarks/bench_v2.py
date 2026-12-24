"""
SquishDB v0.2 Capability & Performance Benchmark vs SQLite & Parquet:
  1. File size of Parquet and SquishDB on the same rows in the same physical order, once in
     original order and once in clustered order (IoT, JSON Logs, E-Commerce)
  2. High-Cardinality Unsorted Point Lookup Latency & Index Size Overhead
     (random UUID lookups on 40,000 rows, each engine with and without an index)
  3. Analytical SQL (GROUP BY + SUM/AVG/COUNT + HAVING) correctness & timing vs SQLite
  4. Durable batched inserts and checkpoint time vs SQLite in WAL mode

latency.py runs every engine of parts 2 to 4 in its own process and keeps the raw samples.
docs/BENCHMARKS.md describes the timing boundaries and the report.

After the timed runs, an untimed pass runs the same SQL on the same files and compares every
value with SQLite. A mismatch raises ResultMismatch and leaves the report unchanged.

    python3 benchmarks/bench_v2.py          full run, writes benchmarks/v2_results.json
    python3 benchmarks/bench_v2.py --smoke  short run on 1/20 of the rows, writes
                                            benchmarks/smoke_results.json, never published
"""

import argparse
import json
import os
import random
import shutil
import sqlite3
import subprocess
import tempfile
import time
from pathlib import Path

import pyarrow as pa
import pyarrow.compute as pc
import pyarrow.parquet as pq

from compare_industry import rows_to_arrow_table
from compare_sqlite import (
    COL_INT,
    COL_REAL,
    COL_TEXT,
    SQUISH_BIN,
    TYPE_SQL,
    gen_app_logs,
    gen_ecommerce,
    gen_high_entropy_mixed,
    pack_stream,
    unpack_export,
)
from latency import dataset_info, measure_ingest, measure_queries, run_settings, series
from result_check import TOLERANCE_LABEL, ResultMismatch, verify_descending, verify_rows
from verify_real_dataset import RpcClient


def gen_multidevice_iot(n=150_000):
    """Realistic multi-device IoT telemetry: 64 independent sensors in different climates/rooms,
    interleaved in arrival order (the classic ClickHouse/TimescaleDB clustering workload!)."""
    rng = random.Random(7)
    cols = [
        ("seq", COL_INT, True, True),
        ("device_id", COL_INT, False, True),
        ("ts_sec", COL_INT, False, True),
        ("temp_c", COL_REAL, False, True),
        ("humidity_pct", COL_REAL, False, True),
        ("pressure_hpa", COL_REAL, False, True),
        ("battery_mv", COL_INT, False, True),
        ("firmware", COL_TEXT, False, True),
    ]
    fws = ["v2.4.1", "v2.4.2", "v2.5.0-rc1"]
    dev_temp = [rng.uniform(-5.0, 38.0) for _ in range(64)]
    dev_hum = [rng.uniform(20.0, 85.0) for _ in range(64)]
    dev_pres = [rng.uniform(990.0, 1030.0) for _ in range(64)]
    dev_bat = [rng.randint(3550, 4150) for _ in range(64)]
    dev_fw = [fws[d % 3] for d in range(64)]
    rows = []
    ts = 1_720_000_000
    for i in range(1, n + 1):
        ts += 5
        d = i % 64
        dev_temp[d] = round(max(-10.0, min(45.0, dev_temp[d] + rng.uniform(-0.08, 0.08))), 2)
        dev_hum[d] = round(max(10.0, min(95.0, dev_hum[d] + rng.uniform(-0.1, 0.1))), 2)
        dev_pres[d] = round(max(980.0, min(1040.0, dev_pres[d] + rng.uniform(-0.03, 0.03))), 2)
        rows.append((
            i,
            1000 + d,
            ts,
            dev_temp[d],
            dev_hum[d],
            dev_pres[d],
            dev_bat[d],
            dev_fw[d],
        ))
    return cols, rows


def mb(b: int) -> float:
    return b / (1024 * 1024)


def fetch_squish(db_path, queries):
    """Run each query through `squishdb rpc` and return one row list per query."""
    client = RpcClient(Path(SQUISH_BIN), Path(db_path))
    try:
        return [client.query(q)[1] for q in queries]
    finally:
        client.close()


def lookup_sql(uuid):
    return f"SELECT id, metric_a FROM mixed WHERE uuid = '{uuid}';"


def verify_lookups(label, sqlite_conn, squish_path, uuids):
    """Compare the rows for each requested UUID, plus five UUIDs that are not in the table."""
    keys = list(dict.fromkeys(uuids)) + [f"00000000-0000-4000-8000-{i:012x}" for i in range(5)]
    queries = [lookup_sql(u) for u in keys]
    expected = [(u, *r) for u, q in zip(keys, queries) for r in sqlite_conn.execute(q).fetchall()]
    actual = [(u, *r) for u, rows in zip(keys, fetch_squish(squish_path, queries)) for r in rows]
    verify_rows(f"{label}: {lookup_sql('<key>')}", ["uuid", "id", "metric_a"], "uuid", expected, actual)


def check_timed_rows(label, latency, expected):
    """`expected` has the SQLite row count of each round."""
    for engine, record in latency["engines"].items():
        counts = record["rows"]["samples"]
        if counts != expected:
            raise ResultMismatch(f"{label}: timed {engine} runs returned {counts} rows, expected {expected}")


def write_sqlite(path, table, cols, rows):
    col_defs = ", ".join(f"{c} {TYPE_SQL[t]}" + (" PRIMARY KEY" if pk else "") for c, t, pk, _ in cols)
    conn = sqlite3.connect(path)
    conn.execute(f"CREATE TABLE {table} ({col_defs})")
    conn.executemany(f"INSERT INTO {table} VALUES ({','.join(['?'] * len(cols))})", rows)
    conn.commit()
    conn.execute("VACUUM")
    conn.close()


def squish_rows(path, table, cols):
    export = subprocess.run([SQUISH_BIN, "export-bin", path, table], capture_output=True, check=True).stdout
    return unpack_export(export, len(cols))


def print_latency(latency):
    for name, engine in latency["engines"].items():
        s = engine["warm_query_ms"]["summary"]
        tail = ", ".join(f"{p} " + (f"{s[p]:.3f} ms" if s[p] is not None else "n/a") for p in ("p95", "p99"))
        print(f"  {name:12s} median {s['median']:.3f} ms, {tail} ({s['n']} samples) | "
              f"open + first query {engine['open_and_first_query_ms']['summary']['median']:.2f} ms | "
              f"peak RSS {mb(engine['peak_rss_bytes']['summary']['median']):.1f} MiB")


PROFILE = "balanced"
# Both Parquet files use these options. One row group holds every row of each dataset.
PARQUET_OPTIONS = {
    "compression": "zstd",
    "compression_level": 9,
    "row_group_size": 1_048_576,
    "use_dictionary": True,
}
# Each round of a latency series runs in a new process per engine. The full run has 1,000 lookups,
# enough for p99, and 200 GROUP BY queries, enough for p95.
FULL = {"mode": "full", "scale": 1, "load_runs": 3, "rounds": 10, "lookups_per_round": 100,
        "group_by_per_round": 20, "ingest_rows": 20_000}
SMOKE = {"mode": "smoke", "scale": 20, "load_runs": 1, "rounds": 2, "lookups_per_round": 10,
         "group_by_per_round": 3, "ingest_rows": 2_000}
LOOKUP_WARMUPS = 20
GROUP_BY_WARMUPS = 3
INGEST_BATCH_ROWS = 1_000


def cluster_table(cols, arrow_table, cluster_cols):
    """Sort like sort_rows_by_cluster in src/lib.rs: ascending keys, NULLs first, then rowid.

    shortcut: Arrow and SquishDB place NaN differently, sort in Python before using a REAL key with NaN."""
    rowid = next(name for name, _, pk, _ in cols if pk)
    keys = [(name, "ascending", "at_start") for name in [*cluster_cols.split(","), rowid]]
    return arrow_table.take(pc.sort_indices(arrow_table, sort_keys=keys))


def arrow_rows(arrow_table):
    return list(zip(*(column.to_pylist() for column in arrow_table.columns)))


def verify_physical_rows(label, table, cols, expected, actual):
    """Require the same rows, bit for bit, in the same order."""
    if len(expected) != len(actual):
        raise ResultMismatch(f"{label}: expected {len(expected)} rows, file has {len(actual)}")
    if pack_stream(table, cols, expected) != pack_stream(table, cols, actual):
        for i, (a, b) in enumerate(zip(expected, actual)):
            if pack_stream(table, cols, [a]) != pack_stream(table, cols, [b]):
                raise ResultMismatch(f"{label}: row {i} expected {a!r}, file has {b!r}")


def time_loads(fn, runs):
    times = []
    for _ in range(runs):
        t0 = time.perf_counter()
        fn()
        times.append((time.perf_counter() - t0) * 1000.0)
    return series(times)


def compare_row_orders(label, table, cols, rows, cluster_cols, load_runs):
    """Write both formats in original and clustered order, verify all four files, and measure them."""
    original = rows_to_arrow_table(cols, rows)
    expected = {"original": rows, "clustered": arrow_rows(cluster_table(cols, original, cluster_cols))}
    stream = pack_stream(table, cols, rows)
    result = {
        "label": label,
        "rows": len(rows),
        "cluster_by": cluster_cols,
        "squish_profile": PROFILE,
        "parquet_options": PARQUET_OPTIONS,
        "pyarrow_version": pa.__version__,
    }
    with tempfile.TemporaryDirectory(prefix="sq_cluster_") as tmp:
        sq_path = os.path.join(tmp, "db.sqlite")
        write_sqlite(sq_path, table, cols, rows)
        result["sqlite_bytes"] = os.path.getsize(sq_path)

        for order, order_rows in expected.items():
            clustered = order == "clustered"
            pq_path = os.path.join(tmp, f"{order}.parquet")
            squish_path = os.path.join(tmp, f"{order}.sqdb")

            def write_parquet():
                data = cluster_table(cols, original, cluster_cols) if clustered else original
                pq.write_table(data, pq_path, **PARQUET_OPTIONS)

            def load_squish():
                if os.path.exists(squish_path):
                    os.remove(squish_path)
                subprocess.run(
                    [SQUISH_BIN, "import-bin", squish_path, PROFILE] + ([cluster_cols] if clustered else []),
                    input=stream,
                    check=True,
                )

            result[f"parquet_{order}_ms"] = time_loads(write_parquet, load_runs)
            result[f"squish_{order}_ms"] = time_loads(load_squish, load_runs)
            result[f"parquet_{order}_bytes"] = os.path.getsize(pq_path)
            result[f"squish_{order}_bytes"] = os.path.getsize(squish_path)

            pq_rows = arrow_rows(pq.read_table(pq_path))
            verify_physical_rows(f"{label} {order} Parquet", table, cols, order_rows, pq_rows)
            verify_physical_rows(
                f"{label} {order} SquishDB", table, cols, order_rows, squish_rows(squish_path, table, cols)
            )
    return result


def run_clustering_bench(size):
    print("=== 1. Parquet and SquishDB File Size in the Same Row Order (Measured) ===")
    cases = [
        ("Multi-Device IoT", "sensors", gen_multidevice_iot, 150_000, "device_id,ts_sec"),
        ("JSON Logs", "logs", gen_app_logs, 80_000, "service,endpoint,level,ts_ms"),
        ("E-Commerce", "orders", gen_ecommerce, 100_000, "country,status,category,created_ts"),
    ]
    results = []
    for name, table, gen_fn, n, cluster_cols in cases:
        cols, rows = gen_fn(n // size["scale"])
        label = f"{name} ({len(rows) / 1000:g}k)"
        r = compare_row_orders(label, table, cols, rows, cluster_cols, size["load_runs"])
        r["dataset"] = dataset_info(gen_fn, len(rows), pack_stream(table, cols, rows))
        print(f"  {label} | SQLite {mb(r['sqlite_bytes']):.2f} MB")
        for order in ("original", "clustered"):
            print(
                f"    {order:9s} | Parquet-Z9 {mb(r[f'parquet_{order}_bytes']):.2f} MB "
                f"({r[f'parquet_{order}_ms']['summary']['median']:.0f} ms) | SquishDB {mb(r[f'squish_{order}_bytes']):.2f} MB "
                f"({r[f'squish_{order}_ms']['summary']['median']:.0f} ms)"
            )
        results.append(r)
    print("  Verified: all files hold the same rows bit for bit, in the expected physical order")
    return results


def run_point_lookup_bench(size):
    cols, rows = gen_high_entropy_mixed(40_000 // size["scale"])
    per_round = size["lookups_per_round"]
    lookups = size["rounds"] * per_round
    print(f"\n=== 2. High-Cardinality UUID Point Lookups ({lookups:,} queries on {len(rows):,} rows) ===")
    key_seed = 123
    uuids = [row[1] for row in random.Random(key_seed).sample(rows, LOOKUP_WARMUPS + lookups)]
    queries = [lookup_sql(u) for u in uuids]
    warmup, timed = queries[:LOOKUP_WARMUPS], queries[LOOKUP_WARMUPS:]

    with tempfile.TemporaryDirectory(prefix="sq_lookup_") as tmp:
        sqlite_scan, sqlite_idx, squish_bloom, squish_idx = (
            os.path.join(tmp, name) for name in ("scan.sqlite", "idx.sqlite", "bloom.sqdb", "idx.sqdb")
        )
        write_sqlite(sqlite_scan, "mixed", cols, rows)
        shutil.copyfile(sqlite_scan, sqlite_idx)
        conn = sqlite3.connect(sqlite_idx)
        conn.execute("CREATE INDEX idx_uuid ON mixed (uuid)")
        conn.commit()
        conn.execute("VACUUM")

        stream = pack_stream("mixed", cols, rows)
        subprocess.run([SQUISH_BIN, "import-bin", squish_bloom, PROFILE], input=stream, check=True)
        shutil.copyfile(squish_bloom, squish_idx)
        subprocess.run(
            [SQUISH_BIN, squish_idx, "-c", "CREATE INDEX idx_uuid ON mixed (uuid);"],
            capture_output=True,
            check=True,
        )

        latency = measure_queries(
            {
                "sqlite_scan": ("sqlite", sqlite_scan),
                "sqlite_idx": ("sqlite", sqlite_idx),
                "squish_bloom": ("squish", squish_bloom),
                "squish_idx": ("squish", squish_idx),
            },
            warmup,
            [timed[i:i + per_round] for i in range(0, lookups, per_round)],
        )
        check_timed_rows("UUID lookup", latency, [per_round] * size["rounds"])
        verify_lookups("UUID lookup (Bloom)", conn, squish_bloom, uuids)
        verify_lookups("UUID lookup (index)", conn, squish_idx, uuids)
        conn.close()

        sizes = {
            "sqlite_no_idx_bytes": os.path.getsize(sqlite_scan),
            "sqlite_with_idx_bytes": os.path.getsize(sqlite_idx),
            "squish_bloom_bytes": os.path.getsize(squish_bloom),
            "squish_idx_bytes": os.path.getsize(squish_idx),
        }
        sizes["sqlite_idx_overhead_bytes"] = sizes["sqlite_with_idx_bytes"] - sizes["sqlite_no_idx_bytes"]
        sizes["squish_idx_overhead_bytes"] = sizes["squish_idx_bytes"] - sizes["squish_bloom_bytes"]
    print_latency(latency)
    print(
        f"  SQLite {mb(sizes['sqlite_no_idx_bytes']):.2f} MB, index +{sizes['sqlite_idx_overhead_bytes']/1024:.0f} KB | "
        f"SquishDB {mb(sizes['squish_bloom_bytes']):.2f} MB, index +{sizes['squish_idx_overhead_bytes']/1024:.0f} KB\n"
        "  Verified: every UUID lookup equals SQLite exactly, including 5 missing keys"
    )
    return {
        "dataset": dataset_info(gen_high_entropy_mixed, len(rows), stream),
        "sql": lookup_sql("<key>"),
        "key_seed": key_seed,
        **sizes,
        "latency": latency,
    }


def run_analytics_bench(size):
    cols, rows = gen_ecommerce(100_000 // size["scale"])
    print(f"\n=== 3. Analytical SQL (GROUP BY + SUM/AVG/COUNT + HAVING) on {len(rows):,} Orders ===")
    query = (
        "SELECT country, COUNT(*) AS orders, SUM(subtotal) AS revenue, AVG(subtotal) AS avg_order "
        "FROM orders WHERE status = 'completed' GROUP BY country HAVING COUNT(*) > 100 ORDER BY revenue DESC;"
    )
    per_round = size["group_by_per_round"]
    with tempfile.TemporaryDirectory(prefix="sq_olap_") as tmp:
        sq_path = os.path.join(tmp, "db.sqlite")
        write_sqlite(sq_path, "orders", cols, rows)
        conn = sqlite3.connect(sq_path)
        sq_rows = conn.execute(query).fetchall()
        conn.close()

        squish_path = os.path.join(tmp, "db.sqdb")
        stream = pack_stream("orders", cols, rows)
        subprocess.run([SQUISH_BIN, "import-bin", squish_path, PROFILE], input=stream, check=True)
        latency = measure_queries(
            {"sqlite": ("sqlite", sq_path), "squish": ("squish", squish_path)},
            [query] * GROUP_BY_WARMUPS,
            [[query] * per_round] * size["rounds"],
        )
        check_timed_rows(query, latency, [len(sq_rows) * per_round] * size["rounds"])
        result = fetch_squish(squish_path, [query])[0]
    columns = ["country", "orders", "revenue", "avg_order"]
    verify_rows(query, columns, "country", sq_rows, result, approx=("revenue", "avg_order"))
    verify_descending(query, columns, "revenue", result)
    print_latency(latency)
    print(f"  Verified: country and COUNT equal SQLite exactly, SUM and AVG within {TOLERANCE_LABEL}")
    return {
        "dataset": dataset_info(gen_ecommerce, len(rows), stream),
        "sql": query,
        "groups": len(sq_rows),
        "latency": latency,
    }


def run_ingest_bench(size):
    n = size["ingest_rows"]
    print(f"\n=== 4. Durable Inserts ({n:,} orders, {INGEST_BATCH_ROWS:,} per transaction) and Checkpoint ===")
    cols, rows = gen_ecommerce(n)

    def check(engine, path):
        if engine == "sqlite":
            conn = sqlite3.connect(path)
            stored = conn.execute("SELECT * FROM orders ORDER BY rowid").fetchall()
            conn.close()
        else:
            stored = squish_rows(path, "orders", cols)
        verify_physical_rows(f"Inserted orders {engine}", "orders", cols, rows, stored)

    with tempfile.TemporaryDirectory(prefix="sq_ingest_") as tmp:
        ingest = measure_ingest(tmp, "orders", n, INGEST_BATCH_ROWS, size["rounds"], check)
    for name, engine in ingest["engines"].items():
        median = {field: record["summary"]["median"] for field, record in engine.items() if field != "settings"}
        print(f"  {name:8s} {median['rows_per_s']:>9,.0f} rows/s | checkpoint {median['checkpoint_ms']:.1f} ms | "
              f"WAL {median['wal_bytes']:,.0f} bytes | file {median['file_bytes']:,.0f} bytes | "
              f"peak RSS {mb(median['peak_rss_bytes']):.1f} MiB")
    print("  Verified: both engines stored the inserted rows bit for bit")
    return {"dataset": dataset_info(gen_ecommerce, n, pack_stream("orders", cols, rows)), **ingest}


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--smoke", action="store_true", help="short run on 1/20 of the rows")
    size = SMOKE if parser.parse_args(argv).smoke else FULL
    report = {
        "verified": True,  # every check below raises on a mismatch
        "run": {**run_settings(size["mode"]), "sizes": size},
        "clustering": run_clustering_bench(size),
        "point_lookups": run_point_lookup_bench(size),
        "analytics": run_analytics_bench(size),
        "ingest": run_ingest_bench(size),
    }
    name = "smoke_results.json" if size is SMOKE else "v2_results.json"
    with open(os.path.join(os.path.dirname(__file__), name), "w", encoding="utf-8", newline="\n") as f:
        json.dump(report, f, indent=2)


if __name__ == "__main__":
    main()
