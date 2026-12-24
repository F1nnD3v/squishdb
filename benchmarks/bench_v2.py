"""
SquishDB v0.2 Capability & Performance Benchmark vs SQLite & Parquet:
  1. File size of Parquet and SquishDB on the same rows in the same physical order, once in
     original order and once in clustered order (IoT, JSON Logs, E-Commerce)
  2. High-Cardinality Unsorted Point Lookup Latency & Index Size Overhead
     (200 random UUID lookups on 40,000 rows: SQLite vs SquishDB Bloom vs SquishDB Indexed+Cache)
  3. Analytical SQL (GROUP BY + SUM/AVG/COUNT + HAVING) correctness & timing vs SQLite

After the timed runs, an untimed pass runs the same SQL on the same files and compares every
value with SQLite. A mismatch raises ResultMismatch and leaves v2_results.json unchanged.
"""

import json
import os
import random
import sqlite3
import statistics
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


def check_timed_rows(label, res, expected):
    if res["matched_rows"] != expected:
        raise ResultMismatch(f"{label}: timed run returned {res['matched_rows']} rows, expected {expected}")


PROFILE = "balanced"
# Both Parquet files use these options. One row group holds every row of each dataset.
PARQUET_OPTIONS = {
    "compression": "zstd",
    "compression_level": 9,
    "row_group_size": 1_048_576,
    "use_dictionary": True,
}
LOAD_RUNS = 3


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


def median_ms(fn):
    times = []
    for _ in range(LOAD_RUNS):
        t0 = time.perf_counter()
        fn()
        times.append((time.perf_counter() - t0) * 1000.0)
    return statistics.median(times)


def compare_row_orders(label, table, cols, rows, cluster_cols):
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
        col_defs = ", ".join(
            f"{c} {TYPE_SQL[t]}" + (" PRIMARY KEY" if pk else "")
            for c, t, pk, _ in cols
        )
        conn = sqlite3.connect(sq_path)
        conn.execute(f"CREATE TABLE {table} ({col_defs})")
        conn.executemany(
            f"INSERT INTO {table} VALUES ({','.join(['?']*len(cols))})", rows
        )
        conn.commit()
        conn.execute("VACUUM")
        conn.close()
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

            result[f"parquet_{order}_ms"] = median_ms(write_parquet)
            result[f"squish_{order}_ms"] = median_ms(load_squish)
            result[f"parquet_{order}_bytes"] = os.path.getsize(pq_path)
            result[f"squish_{order}_bytes"] = os.path.getsize(squish_path)

            export = subprocess.run(
                [SQUISH_BIN, "export-bin", squish_path, table], capture_output=True, check=True
            ).stdout
            pq_rows = arrow_rows(pq.read_table(pq_path))
            verify_physical_rows(f"{label} {order} Parquet", table, cols, order_rows, pq_rows)
            verify_physical_rows(
                f"{label} {order} SquishDB", table, cols, order_rows, unpack_export(export, len(cols))
            )
    return result


def run_clustering_bench():
    print("=== 1. Parquet and SquishDB File Size in the Same Row Order (Measured) ===")
    cases = [
        ("Multi-Device IoT (150k)", "sensors", gen_multidevice_iot, "device_id,ts_sec"),
        ("JSON Logs (80k)", "logs", gen_app_logs, "service,endpoint,level,ts_ms"),
        ("E-Commerce (100k)", "orders", gen_ecommerce, "country,status,category,created_ts"),
    ]
    results = []
    for label, table, gen_fn, cluster_cols in cases:
        cols, rows = gen_fn()
        r = compare_row_orders(label, table, cols, rows, cluster_cols)
        print(f"  {label} | SQLite {mb(r['sqlite_bytes']):.2f} MB")
        for order in ("original", "clustered"):
            print(
                f"    {order:9s} | Parquet-Z9 {mb(r[f'parquet_{order}_bytes']):.2f} MB "
                f"({r[f'parquet_{order}_ms']:.0f} ms) | SquishDB {mb(r[f'squish_{order}_bytes']):.2f} MB "
                f"({r[f'squish_{order}_ms']:.0f} ms)"
            )
        results.append(r)
    print("  Verified: all files hold the same rows bit for bit, in the expected physical order")
    return results


def run_point_lookup_bench():
    print("\n=== 2. High-Cardinality UUID Point Lookups (200 queries on 40k rows) ===")
    cols, rows = gen_high_entropy_mixed(40_000)
    rng = random.Random(123)
    sample_uuids = [rows[rng.randint(0, len(rows) - 1)][1] for _ in range(200)]

    with tempfile.TemporaryDirectory(prefix="sq_lookup_") as tmp:
        # SQLite (unindexed vs indexed)
        sq_path = os.path.join(tmp, "db.sqlite")
        col_defs = ", ".join(
            f"{c} {TYPE_SQL[t]}" + (" PRIMARY KEY" if pk else "")
            for c, t, pk, _ in cols
        )
        conn = sqlite3.connect(sq_path)
        conn.execute(f"CREATE TABLE mixed ({col_defs})")
        conn.executemany(
            f"INSERT INTO mixed VALUES ({','.join(['?']*len(cols))})", rows
        )
        conn.commit()
        conn.execute("VACUUM")
        sqlite_no_idx_sz = os.path.getsize(sq_path)

        t0 = time.perf_counter()
        for u in sample_uuids:
            conn.execute("SELECT id, metric_a FROM mixed WHERE uuid = ?", (u,)).fetchall()
        sqlite_scan_ms = (time.perf_counter() - t0) * 1000.0

        conn.execute("CREATE INDEX idx_uuid ON mixed (uuid)")
        conn.commit()
        conn.execute("VACUUM")
        sqlite_with_idx_sz = os.path.getsize(sq_path)

        t0 = time.perf_counter()
        for u in sample_uuids:
            conn.execute("SELECT id, metric_a FROM mixed WHERE uuid = ?", (u,)).fetchall()
        sqlite_idx_ms = (time.perf_counter() - t0) * 1000.0

        # SquishDB (Bloom-only vs Secondary Index + LRU Cache)
        squish_path = os.path.join(tmp, "db.sqdb")
        stream = pack_stream("mixed", cols, rows)
        subprocess.run(
            [SQUISH_BIN, "import-bin", squish_path, "balanced"],
            input=stream,
            check=True,
        )
        squish_bloom_sz = os.path.getsize(squish_path)

        sql_batch = "\n".join(
            lookup_sql(u) for u in sample_uuids
        ).encode("utf-8")

        p_bloom = subprocess.run(
            [SQUISH_BIN, "bench-lookup", squish_path],
            input=sql_batch,
            capture_output=True,
            check=True,
        )
        bloom_res = json.loads(p_bloom.stdout.decode("utf-8"))
        check_timed_rows("UUID lookup (Bloom)", bloom_res, len(sample_uuids))
        verify_lookups("UUID lookup (Bloom)", conn, squish_path, sample_uuids)

        # Create Secondary Index in SquishDB
        subprocess.run(
            [SQUISH_BIN, squish_path, "-c", "CREATE INDEX idx_uuid ON mixed (uuid);"],
            capture_output=True,
            check=True,
        )
        squish_idx_sz = os.path.getsize(squish_path)

        p_idx = subprocess.run(
            [SQUISH_BIN, "bench-lookup", squish_path],
            input=sql_batch,
            capture_output=True,
            check=True,
        )
        idx_res = json.loads(p_idx.stdout.decode("utf-8"))
        check_timed_rows("UUID lookup (index)", idx_res, len(sample_uuids))
        verify_lookups("UUID lookup (index)", conn, squish_path, sample_uuids)
        conn.close()

        sqlite_idx_overhead = sqlite_with_idx_sz - sqlite_no_idx_sz
        squish_idx_overhead = squish_idx_sz - squish_bloom_sz
        print(
            f"  SQLite (no index):       {sqlite_scan_ms:6.2f} ms total ({sqlite_scan_ms/200:.3f} ms/q) | DB {mb(sqlite_no_idx_sz):.2f} MB\n"
            f"  SQLite (B-tree index):   {sqlite_idx_ms:6.2f} ms total ({sqlite_idx_ms/200:.3f} ms/q) | DB {mb(sqlite_with_idx_sz):.2f} MB (+{sqlite_idx_overhead/1024:.0f} KB index!)\n"
            f"  SquishDB (auto Bloom):   {bloom_res['elapsed_ms']:6.2f} ms total ({bloom_res['avg_ms']:.3f} ms/q) | DB {mb(squish_bloom_sz):.2f} MB (cache hits={bloom_res['cache_hits']})\n"
            f"  SquishDB (2nd Index):    {idx_res['elapsed_ms']:6.2f} ms total ({idx_res['avg_ms']:.3f} ms/q) | DB {mb(squish_idx_sz):.2f} MB (+{squish_idx_overhead/1024:.0f} KB index!)\n"
            "  Verified: every UUID lookup equals SQLite exactly, including 5 missing keys"
        )
        return {
            "sqlite_scan_ms": sqlite_scan_ms,
            "sqlite_idx_ms": sqlite_idx_ms,
            "sqlite_no_idx_bytes": sqlite_no_idx_sz,
            "sqlite_with_idx_bytes": sqlite_with_idx_sz,
            "sqlite_idx_overhead_bytes": sqlite_idx_overhead,
            "squish_bloom_ms": bloom_res["elapsed_ms"],
            "squish_bloom_bytes": squish_bloom_sz,
            "squish_idx_ms": idx_res["elapsed_ms"],
            "squish_idx_bytes": squish_idx_sz,
            "squish_idx_overhead_bytes": squish_idx_overhead,
            "squish_idx_cache_hits": idx_res["cache_hits"],
        }


def run_analytics_bench():
    print("\n=== 3. Analytical SQL (GROUP BY + SUM/AVG/COUNT + HAVING) on 100k Orders ===")
    cols, rows = gen_ecommerce(100_000)
    query = (
        "SELECT country, COUNT(*) AS orders, SUM(subtotal) AS revenue, AVG(subtotal) AS avg_order "
        "FROM orders WHERE status = 'completed' GROUP BY country HAVING COUNT(*) > 100 ORDER BY revenue DESC;"
    )
    with tempfile.TemporaryDirectory(prefix="sq_olap_") as tmp:
        sq_path = os.path.join(tmp, "db.sqlite")
        col_defs = ", ".join(
            f"{c} {TYPE_SQL[t]}" + (" PRIMARY KEY" if pk else "")
            for c, t, pk, _ in cols
        )
        conn = sqlite3.connect(sq_path)
        conn.execute(f"CREATE TABLE orders ({col_defs})")
        conn.executemany(
            f"INSERT INTO orders VALUES ({','.join(['?']*len(cols))})", rows
        )
        conn.commit()
        t0 = time.perf_counter()
        sq_rows = conn.execute(query).fetchall()
        sqlite_ms = (time.perf_counter() - t0) * 1000.0
        conn.close()

        squish_path = os.path.join(tmp, "db.sqdb")
        subprocess.run(
            [SQUISH_BIN, "import-bin", squish_path, "balanced"],
            input=pack_stream("orders", cols, rows),
            check=True,
        )
        p = subprocess.run(
            [SQUISH_BIN, "bench-lookup", squish_path],
            input=(query + "\n").encode("utf-8"),
            capture_output=True,
            check=True,
        )
        sq_res = json.loads(p.stdout.decode("utf-8"))
        check_timed_rows(query, sq_res, len(sq_rows))
        squish_rows = fetch_squish(squish_path, [query])[0]
        columns = ["country", "orders", "revenue", "avg_order"]
        verify_rows(query, columns, "country", sq_rows, squish_rows, approx=("revenue", "avg_order"))
        verify_descending(query, columns, "revenue", squish_rows)
        print(
            f"  SQLite GROUP BY (100k rows):   {sqlite_ms:6.2f} ms ({len(sq_rows)} groups)\n"
            f"  SquishDB GROUP BY (100k rows): {sq_res['elapsed_ms']:6.2f} ms ({sq_res['matched_rows']} groups)\n"
            f"  Verified: country and COUNT equal SQLite exactly, SUM and AVG within {TOLERANCE_LABEL}"
        )
        return {
            "sqlite_ms": sqlite_ms,
            "squish_ms": sq_res["elapsed_ms"],
            "groups": len(sq_rows),
        }


def main():
    c = run_clustering_bench()
    p = run_point_lookup_bench()
    a = run_analytics_bench()
    out_path = os.path.join(os.path.dirname(__file__), "v2_results.json")
    with open(out_path, "w", encoding="utf-8") as f:
        json.dump({"verified": True, "clustering": c, "point_lookups": p, "analytics": a}, f, indent=2)


if __name__ == "__main__":
    main()
