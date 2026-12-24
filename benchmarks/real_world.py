#!/usr/bin/env python3
"""
Real-dataset benchmark: SquishDB vs SQLite vs DuckDB on the same rows.

The script loads a CSV or Parquet file, converts every column to INTEGER, REAL or
TEXT (timestamps become integer epochs), writes the identical rows into each engine,
and reports:

  1. Disk size: source file, Parquet (Zstd level 9), vacuumed SQLite (with and
     without a timestamp index), DuckDB after CHECKPOINT, and SquishDB.
  2. Ingest time per engine.
  3. Warm query latency (median of --runs after one warmup) for a full scan
     aggregate, a time-range filter (written with >= AND <= and with BETWEEN),
     low- and high-cardinality GROUP BY, a time-bucket GROUP BY and a text
     equality filter. Every result is cross-checked against SQLite.

Ingest timing starts from rows already in memory. SQLite uses executemany in one
transaction plus VACUUM, DuckDB uses CREATE TABLE AS from an Arrow table, and
SquishDB uses `squishdb import-bin` (run `cargo build --release` first). Add
--measure-binding to also time the Python binding's bulk_insert.

Engines run in-process through Python: sqlite3, duckdb and the SquishDB ctypes
binding in bindings/python. Install the comparison engines with:

    python3 -m pip install duckdb pyarrow

Presets (the data files are not downloaded by this script):

  flights   nycflights13 flights.csv (336,776 US domestic flights from NYC, 2013).
            The CSV ships inside the nycflights13 sdist on PyPI:
              pip download --no-deps --no-binary :all: nycflights13
              unzip nycflights13-*/nycflights13/data/flights.csv.zip
  nyc-taxi  NYC TLC yellow taxi trip records, one month of Parquet, e.g.
            https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet
  xauusd    Tick CSV with a time column plus bid and ask, e.g. an MT5 export.
            Override column names with --ts-col, --value-col and --delimiter.

Examples:

    python3 benchmarks/real_world.py --preset flights --file flights.csv
    python3 benchmarks/real_world.py --preset nyc-taxi --file yellow_tripdata_2024-01.parquet
    python3 benchmarks/real_world.py --preset xauusd --file XAUUSD_ticks.csv \\
        --ts-col time --ts-unit ms --value-col bid
    # MT5 "Export ticks" files are tab-separated with separate <DATE> and <TIME>:
    python3 benchmarks/real_world.py --preset xauusd --file XAUUSD.csv \\
        --delimiter tab --ts-col "<DATE>+<TIME>" --ts-format "%Y.%m.%d %H:%M:%S.%f" \\
        --ts-unit ms --value-col "<BID>"
"""

from __future__ import annotations

import argparse
import contextlib
import decimal
import json
import math
import os
import shutil
import sqlite3
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Optional

BENCH_DIR = Path(__file__).resolve().parent
ROOT = BENCH_DIR.parent
for _p in (str(ROOT / "bindings" / "python"), str(BENCH_DIR)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

try:
    import duckdb
except ImportError:
    duckdb = None  # type: ignore[assignment]

try:
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.csv as pacsv
    import pyarrow.parquet as pq
except ImportError:
    pa = pc = pacsv = pq = None  # type: ignore[assignment]

import squishdb  # noqa: E402  (bindings/python, loads target/release/libsquishdb)
from compare_sqlite import COL_INT, COL_REAL, COL_TEXT, SQUISH_BIN, pack_stream  # noqa: E402
from result_check import floats_close  # noqa: E402

REQUIRED_ENGINES = ("sqlite", "duckdb", "squishdb")
COMPARE_ENGINES = ("duckdb", "squishdb")

PRESETS: dict[str, dict[str, Any]] = {
    "flights": {
        "table": "flights",
        "ts_col": "time_hour",
        "ts_unit": "s",
        "group_low": "carrier",
        "group_high": "tailnum",
        "value_col": "arr_delay",
        "sum_col": "distance",
        "eq_col": "dest",
        "bucket_s": 86_400,
    },
    "nyc-taxi": {
        "table": "trips",
        "ts_col": "tpep_pickup_datetime",
        "ts_unit": "s",
        "group_low": "payment_type",
        "group_high": "PULocationID",
        "value_col": "fare_amount",
        "sum_col": "trip_distance",
        "eq_col": "store_and_fwd_flag",
        "bucket_s": 3_600,
    },
    "xauusd": {
        "table": "ticks",
        "ts_col": "time",
        "ts_unit": "ms",
        "group_low": None,
        "group_high": None,
        "value_col": "bid",
        "sum_col": None,
        "eq_col": None,
        "bucket_s": 60,
    },
}

UNIT_PER_S = {"s": 1, "ms": 1_000, "us": 1_000_000, "ns": 1_000_000_000}


# ---------------------------------------------------------------------------
# Loading and normalization
# ---------------------------------------------------------------------------

def read_source(path: Path, delimiter: str) -> pa.Table:
    if path.suffix.lower() == ".parquet":
        return pq.read_table(path)
    delim = "\t" if delimiter == "tab" else delimiter
    opts = pacsv.ParseOptions(delimiter=delim)
    conv = pacsv.ConvertOptions(null_values=["", "NA", "NULL", "null"], strings_can_be_null=True)
    return pacsv.read_csv(path, parse_options=opts, convert_options=conv)


def build_ts_column(tbl: pa.Table, spec: str, fmt: Optional[str], unit: str) -> pa.Array:
    """Return the timestamp column as int64 epochs in `unit`.

    `spec` is a column name, or two names joined with '+' (date and time columns)."""
    if spec in tbl.column_names:
        col = tbl[spec]
    else:
        parts = spec.split("+")
        if len(parts) == 2:
            missing = [p for p in parts if p not in tbl.column_names]
            if missing:
                raise SystemExit(
                    f"Timestamp column {', '.join(repr(p) for p in missing)} not found. "
                    f"Columns: {', '.join(tbl.column_names)}"
                )
            col = pc.binary_join_element_wise(
                pc.cast(tbl[parts[0]], pa.string()), pc.cast(tbl[parts[1]], pa.string()), " "
            )
        else:
            raise SystemExit(
                f"Timestamp column {spec!r} not found. Columns: {', '.join(tbl.column_names)}"
            )
    if pa.types.is_integer(col.type):
        return pc.cast(col, pa.int64())
    if pa.types.is_string(col.type) or pa.types.is_large_string(col.type):
        if fmt and fmt.endswith(".%f"):
            # Arrow's strptime has no %f, so parse the fraction separately.
            parts = pc.extract_regex(pc.cast(col, pa.string()), r"^(?P<base>.*?)(?:\.(?P<frac>\d{1,9}))?$")
            base = pc.strptime(pc.struct_field(parts, "base"), format=fmt[:-3], unit="ns",
                               error_is_null=False)
            frac = pc.struct_field(parts, "frac")
            frac = pc.if_else(pc.equal(frac, ""), "0", frac)
            frac_ns = pc.cast(pc.utf8_rpad(frac, width=9, padding="0"), pa.int64())
            ns = pc.add(pc.cast(base, pa.int64()), frac_ns)
            return pc.divide(ns, pa.scalar(1_000_000_000 // UNIT_PER_S[unit], pa.int64()))
        if fmt:
            col = pc.strptime(col, format=fmt, unit="ns", error_is_null=False)
        else:
            try:
                col = pc.cast(pc.cast(col, pa.timestamp("ns", tz="UTC")), pa.timestamp("ns"))
            except pa.ArrowInvalid:
                try:
                    col = pc.cast(col, pa.timestamp("ns"))
                except pa.ArrowInvalid as exc:
                    raise SystemExit(f"Cannot parse timestamps in {spec!r} ({exc}); pass --ts-format") from exc
    if pa.types.is_timestamp(col.type):
        ns = pc.cast(pc.cast(col, pa.timestamp("ns")), pa.int64())
        return pc.divide(ns, pa.scalar(1_000_000_000 // UNIT_PER_S[unit], pa.int64()))
    raise SystemExit(f"Cannot turn column {spec!r} of type {col.type} into an epoch")


def normalize(tbl: pa.Table, ts_spec: str, ts_name: str, fmt: Optional[str], unit: str) -> pa.Table:
    """Map every column to int64, float64 or string so all engines store the same values."""
    ts = build_ts_column(tbl, ts_spec, fmt, unit)
    drop = {ts_spec} if ts_spec in tbl.column_names else set(ts_spec.split("+"))
    cols, names = [], []
    for name in tbl.column_names:
        if name in drop:
            continue
        col = tbl[name]
        t = col.type
        if pa.types.is_dictionary(t):
            col = pc.cast(col, t.value_type)
            t = col.type
        if pa.types.is_boolean(t) or pa.types.is_integer(t):
            col = pc.cast(col, pa.int64())
        elif pa.types.is_floating(t) or pa.types.is_decimal(t):
            col = pc.cast(col, pa.float64())
        elif pa.types.is_timestamp(t):
            col = pc.divide(pc.cast(pc.cast(col, pa.timestamp("ns")), pa.int64()),
                            pa.scalar(1_000_000_000 // UNIT_PER_S[unit], pa.int64()))
        elif pa.types.is_date(t):
            col = pc.cast(pc.cast(col, pa.date32()), pa.int32()).cast(pa.int64())
        elif pa.types.is_string(t) or pa.types.is_large_string(t) or pa.types.is_null(t):
            col = pc.cast(col, pa.string())
        else:
            col = pc.cast(col, pa.string())
        cols.append(col)
        names.append(sanitize(name))
    cols.append(ts)
    names.append(ts_name)
    return pa.table(cols, names=names)


def sanitize(name: str) -> str:
    out = "".join(ch if ch.isalnum() or ch == "_" else "_" for ch in name).strip("_")
    return out or "col"


def sql_type(t: pa.DataType) -> str:
    if pa.types.is_integer(t):
        return "INTEGER"
    if pa.types.is_floating(t):
        return "REAL"
    return "TEXT"


# ---------------------------------------------------------------------------
# Engines
# ---------------------------------------------------------------------------

def file_bytes(path: Path) -> int:
    total = 0
    for suffix in ("", "-wal", ".wal"):
        p = Path(str(path) + suffix)
        if p.exists():
            total += p.stat().st_size
    return total


def build_sqlite(path: Path, table: str, ddl: str, rows: list, ts: str) -> dict:
    t0 = time.perf_counter()
    with contextlib.closing(sqlite3.connect(path)) as conn:
        conn.execute(f"CREATE TABLE {table} ({ddl})")
        ph = ", ".join("?" * len(rows[0]))
        conn.executemany(f"INSERT INTO {table} VALUES ({ph})", rows)
        conn.commit()
        conn.execute("VACUUM")
    ingest = time.perf_counter() - t0
    size = file_bytes(path)
    with contextlib.closing(sqlite3.connect(path)) as conn:
        conn.execute(f"CREATE INDEX idx_{table}_ts ON {table} ({ts})")
        conn.commit()
        conn.execute("VACUUM")
    return {"ingest_s": ingest, "bytes": size, "bytes_with_ts_index": file_bytes(path)}


def build_duckdb(path: Path, table: str, arrow_tbl: pa.Table, threads: Optional[int] = None) -> dict:
    t0 = time.perf_counter()
    with contextlib.closing(duckdb.connect(str(path))) as conn:
        if threads is not None:
            conn.execute(f"SET threads = {threads}")
        conn.register("src_arrow", arrow_tbl)
        conn.execute(f"CREATE TABLE {table} AS SELECT * FROM src_arrow")
        conn.unregister("src_arrow")
        conn.execute("CHECKPOINT")
    return {"ingest_s": time.perf_counter() - t0, "bytes": file_bytes(path)}


def build_squish(path: Path, table: str, arrow_tbl: pa.Table, rows: list, profile: str,
                 cluster: Optional[str]) -> dict:
    """Load through `squishdb import-bin`, the native bulk path the other benchmarks use.

    Packing rows into the stream format runs in Python and is excluded from the timing,
    the same way DuckDB's timing starts from an Arrow table already in memory."""
    type_code = {"INTEGER": COL_INT, "REAL": COL_REAL, "TEXT": COL_TEXT}
    columns = [(n, type_code[sql_type(f.type)], False, False)
               for n, f in zip(arrow_tbl.column_names, arrow_tbl.schema)]
    stream = pack_stream(table, columns, rows)
    cmd = [str(SQUISH_BIN), "import-bin", str(path), profile] + ([cluster] if cluster else [])
    t0 = time.perf_counter()
    try:
        subprocess.run(cmd, input=stream, check=True, capture_output=True)
    except FileNotFoundError as exc:
        raise SystemExit(f"{SQUISH_BIN} not found. Run: cargo build --release") from exc
    except subprocess.CalledProcessError as exc:
        stderr = exc.stderr.decode("utf-8", errors="replace").strip() if exc.stderr else ""
        detail = f"\n{stderr}" if stderr else ""
        raise SystemExit(f"squishdb import-bin failed (exit {exc.returncode}): {cmd}{detail}") from exc
    return {"ingest_s": time.perf_counter() - t0, "bytes": file_bytes(path)}


def time_binding_insert(path: Path, table: str, ddl: str, rows: list, profile: str) -> float:
    """Time Connection.bulk_insert in the Python binding (one ctypes call per value)."""
    t0 = time.perf_counter()
    with contextlib.closing(squishdb.connect(path, compression=profile)) as conn:
        conn.execute(f"CREATE TABLE {table} ({ddl});")
        step = 262_144
        for i in range(0, len(rows), step):
            conn.bulk_insert(table, rows[i:i + step])
        conn.checkpoint()
    return time.perf_counter() - t0


# ---------------------------------------------------------------------------
# Queries
# ---------------------------------------------------------------------------

def make_queries(cfg: dict, table: str, ts: str, lo: int, hi: int, eq_value: Optional[str]) -> list:
    """Return (name, sql) pairs. `sql` is a string, or a dict keyed by engine with a
    "default" entry when one engine needs different syntax for the same query."""
    v = cfg["value_col"]
    q: list = []
    agg = f"COUNT(*), AVG({v})" + (f", SUM({cfg['sum_col']})" if cfg.get("sum_col") else "")
    q.append(("full scan aggregate", f"SELECT {agg} FROM {table}"))
    rng = f"SELECT COUNT(*), AVG({v}), MIN({v}), MAX({v}) FROM {table} WHERE "
    q.append(("time range, 1/12 of span (>= AND <=)", rng + f"{ts} >= {lo} AND {ts} <= {hi}"))
    q.append(("same range written as BETWEEN", rng + f"{ts} BETWEEN {lo} AND {hi}"))
    for key in ("group_low", "group_high"):
        g = cfg.get(key)
        if g:
            q.append((f"GROUP BY {g}", f"SELECT {g}, COUNT(*), AVG({v}) FROM {table} GROUP BY {g}"))
    b = cfg["bucket_s"] * UNIT_PER_S[cfg["ts_unit"]]
    # SQLite and SquishDB divide integers with "/"; DuckDB's "/" returns DOUBLE, so it uses "//".
    bucket = f"SELECT {ts} / {b}, COUNT(*), AVG({v}) FROM {table} GROUP BY {ts} / {b}"
    q.append((f"time bucket GROUP BY ({cfg['bucket_s']} s)",
              {"default": bucket, "duckdb": bucket.replace(f"{ts} / {b}", f"{ts} // {b}")}))
    if cfg.get("eq_col") and eq_value is not None:
        e = cfg["eq_col"]
        lit = eq_value.replace("'", "''")
        q.append((f"text equality {e} = '{eq_value}'",
                  f"SELECT COUNT(*), AVG({v}) FROM {table} WHERE {e} = '{lit}'"))
    return q


def _cell_sort_key(x: Any) -> tuple:
    if x is None:
        return (0,)
    if isinstance(x, (int, float, decimal.Decimal)):
        return (1, x)
    if isinstance(x, str):
        return (2, x)
    if isinstance(x, bytes):
        return (3, x)
    return (4, str(type(x)), str(x))


def norm_result(rows: list) -> list:
    out = []
    for r in rows:
        nr = []
        for x in r:
            if isinstance(x, float):
                nr.append(None if math.isnan(x) else x)
            elif isinstance(x, decimal.Decimal):
                nr.append(None if x.is_nan() else x)
            elif isinstance(x, bool):
                nr.append(int(x))
            else:
                nr.append(x)
        out.append(tuple(nr))
    # Engines order GROUP BY output and NULLs differently, so compare sorted rows.
    return sorted(out, key=lambda row: tuple(_cell_sort_key(x) for x in row))


def results_match(a: list, b: list) -> bool:
    if len(a) != len(b):
        return False
    for ra, rb in zip(a, b):
        if len(ra) != len(rb):
            return False
        for x, y in zip(ra, rb):
            if isinstance(x, float) or isinstance(y, float):
                if x is None or y is None:
                    if x is not y:
                        return False
                elif not isinstance(x, (int, float, decimal.Decimal)) or not isinstance(
                    y, (int, float, decimal.Decimal)
                ):
                    return False
                elif not floats_close(float(x), float(y)):
                    return False
            elif x != y:
                return False
    return True


def query_matched(q: dict[str, Any]) -> bool:
    if q.get("errors"):
        return False
    ms = q.get("ms", {})
    if any(ms.get(eng) is None for eng in REQUIRED_ENGINES):
        return False
    rm = q.get("results_match", {})
    return all(rm.get(eng) is True for eng in COMPARE_ENGINES)


def _require_optional_deps() -> None:
    missing = [name for name, mod in (("duckdb", duckdb), ("pyarrow", pa)) if mod is None]
    if missing:
        sys.exit(
            f"Missing dependency ({', '.join(missing)}). Run: python3 -m pip install duckdb pyarrow"
        )


def time_query(fn: Callable[[], list], runs: int) -> tuple[float, list]:
    result = fn()  # warmup
    samples = []
    for _ in range(runs):
        t0 = time.perf_counter()
        fn()
        samples.append((time.perf_counter() - t0) * 1000.0)
    return statistics.median(samples), result


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

def fmt_bytes(n: Optional[int]) -> str:
    if n is None:
        return "n/a"
    return f"{n / 1_048_576:,.2f} MB"


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--file", required=True, type=Path, help="CSV or Parquet source file")
    ap.add_argument("--preset", choices=sorted(PRESETS), required=True)
    ap.add_argument("--table")
    ap.add_argument("--ts-col", help="timestamp column, or DATE+TIME to join two columns")
    ap.add_argument("--ts-format", help="strptime format for string timestamps")
    ap.add_argument("--ts-unit", choices=sorted(UNIT_PER_S))
    ap.add_argument("--value-col")
    ap.add_argument("--delimiter", default=",", help="CSV delimiter, or 'tab'")
    ap.add_argument("--limit", type=int, help="use only the first N rows")
    ap.add_argument("--profile", default="balanced", choices=["fast", "balanced", "max"])
    ap.add_argument("--cluster-by-ts", action="store_true", help="CREATE TABLE ... CLUSTER BY (ts) in SquishDB")
    ap.add_argument("--runs", type=int, default=7)
    ap.add_argument("--measure-binding", action="store_true",
                    help="also time Connection.bulk_insert in the Python binding")
    ap.add_argument("--threads", type=int, help="DuckDB thread count (default: all cores)")
    ap.add_argument("--keep", type=Path, help="keep the generated database files in this directory")
    ap.add_argument("--json-out", type=Path)
    args = ap.parse_args()
    if args.limit is not None and args.limit <= 0:
        ap.error("--limit must be > 0")
    if args.runs <= 0:
        ap.error("--runs must be > 0")
    if args.threads is not None and args.threads <= 0:
        ap.error("--threads must be > 0")
    _require_optional_deps()

    cfg = dict(PRESETS[args.preset])
    for key in ("table", "ts_col", "ts_unit", "value_col"):
        if getattr(args, key) is not None:
            cfg[key] = getattr(args, key)
    table = cfg["table"]
    ts = "ts"

    t0 = time.perf_counter()
    raw = read_source(args.file, args.delimiter)
    if args.limit is not None:
        raw = raw.slice(0, args.limit)
    arrow_tbl = normalize(raw, cfg["ts_col"], ts, args.ts_format, cfg["ts_unit"])
    for key in ("value_col", "sum_col", "group_low", "group_high", "eq_col"):
        if cfg.get(key):
            cfg[key] = sanitize(cfg[key])
            if cfg[key] not in arrow_tbl.column_names:
                sys.exit(f"Column {cfg[key]!r} not found. Columns: {', '.join(arrow_tbl.column_names)}")
    if arrow_tbl.num_rows == 0:
        sys.exit("Source has no rows")
    ts_min = pc.min(arrow_tbl[ts]).as_py()
    ts_max = pc.max(arrow_tbl[ts]).as_py()
    if ts_min is None or ts_min < 0:
        sys.exit("Timestamp column has NULLs only or negative epochs; check --ts-col/--ts-format")
    span = ts_max - ts_min
    lo = ts_min + int(span * 0.40)
    hi = lo + span // 12
    eq_value = None
    if cfg.get("eq_col"):
        vc = pc.value_counts(arrow_tbl[cfg["eq_col"]]).to_pylist()
        vc = [x for x in vc if x["values"] is not None]
        if vc:
            # second most common value, so the filter keeps a minority of rows
            vc.sort(key=lambda x: -x["counts"])
            eq_value = str(vc[min(1, len(vc) - 1)]["values"])
    rows = list(zip(*[c.to_pylist() for c in arrow_tbl.columns]))
    ddl = ", ".join(f"{n} {sql_type(f.type)}" for n, f in zip(arrow_tbl.column_names, arrow_tbl.schema))
    print(f"Loaded {len(rows):,} rows x {arrow_tbl.num_columns} columns from {args.file.name} "
          f"in {time.perf_counter() - t0:.1f} s")

    workdir = Path(tempfile.mkdtemp(prefix="squish_real_"))
    report: dict[str, Any] = {
        "preset": args.preset,
        "source": args.file.name,
        "rows": len(rows),
        "columns": arrow_tbl.num_columns,
        "profile": args.profile,
        "cluster_by_ts": args.cluster_by_ts,
        "cpu_count": os.cpu_count(),
        "versions": {
            "sqlite": sqlite3.sqlite_version,
            "duckdb": duckdb.__version__,
            "squishdb": squishdb.version(),
        },
    }
    try:
        src_bytes = args.file.stat().st_size
        pq_path = workdir / "data.parquet"
        pq.write_table(arrow_tbl, pq_path, compression="zstd", compression_level=9)
        report["sizes"] = {"source": src_bytes, "parquet_zstd9": pq_path.stat().st_size}

        print("Building SQLite ...")
        sl = build_sqlite(workdir / "data.sqlite", table, ddl, rows, ts)
        print("Building DuckDB ...")
        dk = build_duckdb(workdir / "data.duckdb", table, arrow_tbl, args.threads)
        print("Building SquishDB ...")
        sq = build_squish(workdir / "data.sqdb", table, arrow_tbl, rows, args.profile,
                          ts if args.cluster_by_ts else None)
        if args.measure_binding:
            print("Timing the Python binding bulk_insert ...")
            report["binding_bulk_insert_s"] = time_binding_insert(
                workdir / "binding.sqdb", table, ddl, rows, args.profile)
        del rows
        report["sizes"].update({
            "sqlite": sl["bytes"],
            "sqlite_with_ts_index": sl["bytes_with_ts_index"],
            "duckdb": dk["bytes"],
            "squishdb": sq["bytes"],
        })
        report["ingest_s"] = {"sqlite": sl["ingest_s"], "duckdb": dk["ingest_s"], "squishdb": sq["ingest_s"]}

        with contextlib.ExitStack() as stack:
            sconn = stack.enter_context(contextlib.closing(sqlite3.connect(workdir / "data.sqlite")))
            dconn = stack.enter_context(
                contextlib.closing(duckdb.connect(str(workdir / "data.duckdb"), read_only=True))
            )
            if args.threads is not None:
                dconn.execute(f"SET threads = {args.threads}")
            qconn = stack.enter_context(
                contextlib.closing(squishdb.connect(workdir / "data.sqdb", read_only=True))
            )

            engines = {
                "sqlite": lambda s: sconn.execute(s).fetchall(),
                "duckdb": lambda s: dconn.execute(s).fetchall(),
                "squishdb": lambda s: qconn.execute(s).fetchall(),
            }
            report["queries"] = []
            for name, spec in make_queries(cfg, table, ts, lo, hi, eq_value):
                entry: dict[str, Any] = {"name": name, "sql": spec, "ms": {}}
                results = {}
                for eng, run in engines.items():
                    sql = spec if isinstance(spec, str) else spec.get(eng, spec["default"])
                    try:
                        ms, res = time_query(lambda r=run, q=sql: r(q), args.runs)
                        entry["ms"][eng] = ms
                        results[eng] = norm_result(res)
                    except Exception as exc:  # report unsupported SQL instead of aborting
                        entry["ms"][eng] = None
                        entry.setdefault("errors", {})[eng] = str(exc)[:200]
                base = results.get("sqlite")
                entry["results_match"] = {
                    eng: results_match(base, results[eng])
                    for eng in COMPARE_ENGINES
                    if base is not None and eng in results
                }
                report["queries"].append(entry)
    finally:
        if args.keep:
            args.keep.mkdir(parents=True, exist_ok=True)
            for f in workdir.iterdir():
                shutil.move(str(f), args.keep / f.name)
        shutil.rmtree(workdir, ignore_errors=True)

    print_report(report)
    if args.json_out:
        args.json_out.write_text(json.dumps(report, indent=2), encoding="utf-8")
        print(f"\nWrote {args.json_out}")
    bad = [q["name"] for q in report["queries"] if not query_matched(q)]
    if bad:
        print(f"\nQuery errors or mismatches in: {', '.join(bad)}")
        return 1
    return 0


def print_report(r: dict) -> None:
    s = r["sizes"]
    sq = s["squishdb"]
    print(f"\n{r['preset']}: {r['rows']:,} rows, {r['columns']} columns, "
          f"profile={r['profile']}, cluster_by_ts={r['cluster_by_ts']}, cpus={r['cpu_count']}")
    print(f"versions: {r['versions']}")
    print("\n| Storage | Size | SquishDB is smaller by |")
    print("|---|---:|---:|")
    for label, key in (("Source file", "source"), ("Parquet (Zstd L9)", "parquet_zstd9"),
                       ("SQLite (vacuumed)", "sqlite"), ("SQLite + ts index", "sqlite_with_ts_index"),
                       ("DuckDB", "duckdb"), ("SquishDB", "squishdb")):
        ratio = "" if key == "squishdb" else f"{s[key] / sq:.2f}x"
        print(f"| {label} | {fmt_bytes(s[key])} | {ratio} |")
    i = r["ingest_s"]
    n = r["rows"]
    print("\n| Ingest | SQLite | DuckDB | SquishDB |")
    print("|---|---:|---:|---:|")
    print(f"| seconds | {i['sqlite']:.2f} | {i['duckdb']:.2f} | {i['squishdb']:.2f} |")
    print(f"| rows/s | {n / i['sqlite']:,.0f} | {n / i['duckdb']:,.0f} | {n / i['squishdb']:,.0f} |")
    if "binding_bulk_insert_s" in r:
        b = r["binding_bulk_insert_s"]
        print(f"\nPython binding bulk_insert: {b:.2f} s ({n / b:,.0f} rows/s)")
    print("\n| Query (median ms, warm) | SQLite | DuckDB | SquishDB | Results match |")
    print("|---|---:|---:|---:|---|")
    for q in r["queries"]:
        cells = []
        for eng in REQUIRED_ENGINES:
            v = q["ms"].get(eng)
            cells.append("error" if v is None else f"{v:.2f}")
        match = "yes" if query_matched(q) else "no"
        print(f"| {q['name']} | {' | '.join(cells)} | {match} |")
        for eng, err in q.get("errors", {}).items():
            print(f"    {eng} error: {err}")


if __name__ == "__main__":
    sys.exit(main())
