#!/usr/bin/env python3
"""
Real workloads: SquishDB against SQLite, DuckDB and Parquet (Zstd level 9, queried by DuckDB).

One command per preset downloads the pinned source files, loads the same rows into every engine,
checks the stored rows and every query result, and writes benchmarks/real_<preset>_results.json:

    python3 benchmarks/real_world.py --preset flights      336,776 flights, 2013
    python3 benchmarks/real_world.py --preset nyc-taxi     2,964,624 taxi trips, January 2024
    python3 benchmarks/real_world.py --preset clickbench   1,000,000 web page views, --scale up to 100 files
    python3 benchmarks/real_world.py --preset tpch         generated TPC-H tables, --scale is the scale factor (0.1)
    python3 benchmarks/real_world.py --preset gharchive    one hour of GitHub events, --scale is the hours
    python3 benchmarks/real_world.py --preset ticks --file XAUUSD.csv    your own tick export

Run `cargo build --release` and `python3 -m pip install duckdb pyarrow` first. A result that differs
from SQLite stops the run with an error and no report. --fixture runs a preset on small invented data.
docs/BENCHMARKS.md describes the report, the timing boundaries, the disk space and the licences.

The tick preset reads MT5 "Export ticks" files with separate <DATE> and <TIME> columns like this:

    python3 benchmarks/real_world.py --preset ticks --file XAUUSD.csv --delimiter tab \\
        --ts-col "<DATE>+<TIME>" --ts-format "%Y.%m.%d %H:%M:%S.%f" --value-col "<BID>"
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import math
import os
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
import zipfile
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timedelta, timezone
from pathlib import Path
from typing import Any, BinaryIO, Iterator, Optional

try:
    import duckdb
    import pyarrow as pa
    import pyarrow.compute as pc
    import pyarrow.csv as pacsv
    import pyarrow.parquet as pq
except ImportError as exc:
    sys.exit(f"{exc}. Run: python3 -m pip install duckdb pyarrow")

from bench_v2 import PARQUET_OPTIONS
from compare_sqlite import COL_INT, COL_REAL, COL_TEXT, SQUISH_BIN, pack_header, pack_rows
from latency import (
    LOAD_BATCH_ROWS,
    alternate,
    measure_queries,
    require,
    run_settings,
    run_worker,
    series,
    windows_peak_rss,
)
from real_fixtures import write_fixture
from real_presets import (
    CLICKBENCH_QUERIES,
    GHARCHIVE_DAY,
    GHARCHIVE_FIRST_HOUR,
    GHARCHIVE_QUERIES,
    PRESETS,
    SECONDS as UNIT_PER_S,
    TPCH_QUERIES,
    clickbench_queries,
    dialect,
    time_series_queries,
)
from result_check import TOLERANCE_LABEL, ResultMismatch, verify_result

BENCH_DIR = Path(__file__).resolve().parent
ENGINES = ("sqlite", "duckdb", "parquet", "squishdb")
PROFILE = "balanced"
LOAD_ROUNDS = 3
SMALL_RUN = {"rounds": 1, "samples": 2, "load_rounds": 1}  # --fixture and --limit
FIXTURE_TPCH_SCALE = 0.01


# ---------------------------------------------------------------------------
# Sources
# ---------------------------------------------------------------------------

def file_record(path: Path) -> dict:
    digest = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            digest.update(chunk)
    return {"bytes": path.stat().st_size, "sha256": digest.hexdigest()}


def fetch(source: dict, data_dir: Path) -> tuple[Path, dict]:
    """Download a source once and compare it with its pinned SHA-256."""
    path = data_dir / source["url"].rsplit("/", 1)[1]
    if not path.exists():
        print(f"Downloading {source['url']}", flush=True)
        data_dir.mkdir(parents=True, exist_ok=True)
        part = path.with_name(path.name + ".part")
        request = urllib.request.Request(source["url"], headers={"User-Agent": "squishdb-benchmark"})
        with urllib.request.urlopen(request, timeout=60) as response, open(part, "wb") as f:
            while chunk := response.read(1 << 20):
                f.write(chunk)
        # A closed connection ends the loop without an error, and not every file has a pinned hash.
        length = response.headers.get("Content-Length")
        require(length in (None, str(part.stat().st_size)), f"{source['url']}: the download is incomplete, run again")
        part.replace(path)
    record = file_record(path)
    pinned = source.get("sha256")
    require(pinned in (None, record["sha256"]),
            f"{path} has SHA-256 {record['sha256']}, expected {pinned}. Delete it to download it again.")
    downloaded = datetime.fromtimestamp(path.stat().st_mtime, timezone.utc).date().isoformat()
    return path, {"url": source["url"], "published": source.get("published"), "downloaded": downloaded,
                  **record, "pinned": pinned is not None}


def preset_sources(preset: str, scale: float) -> list[dict]:
    """The pinned files, and for a larger --scale the next files of the same dataset without a pin."""
    sources = list(PRESETS[preset]["sources"])
    for i in range(1, int(scale)):
        if preset == "clickbench":
            sources.append({"url": sources[0]["url"].replace("hits_0", f"hits_{i}"), "published": "2022-07-03"})
        elif preset == "gharchive":
            hour = datetime.fromisoformat(GHARCHIVE_DAY) + timedelta(hours=GHARCHIVE_FIRST_HOUR + i)
            sources.append({"url": f"https://data.gharchive.org/{hour:%Y-%m-%d}-{hour.hour}.json.gz",
                            "published": f"{hour:%Y-%m-%d}"})
    return sources


# ---------------------------------------------------------------------------
# Loading and normalization
# ---------------------------------------------------------------------------

def read_source(path: Path, delimiter: str) -> pa.Table:
    if path.name.endswith(".tar.gz"):  # the nycflights13 package holds flights.csv in a zip file
        with tarfile.open(path) as tar:
            member = next(m for m in tar if m.name.endswith("/data/flights.csv.zip"))
            with zipfile.ZipFile(io.BytesIO(tar.extractfile(member).read())) as z:
                path = io.BytesIO(z.read("flights.csv"))
    elif path.suffix.lower() == ".parquet":
        return pq.read_table(path)
    delim = "\t" if delimiter == "tab" else delimiter
    opts = pacsv.ParseOptions(delimiter=delim)
    conv = pacsv.ConvertOptions(null_values=["", "NA", "NULL", "null"], strings_can_be_null=True)
    return pacsv.read_csv(path, parse_options=opts, convert_options=conv)


def to_epoch(ns: pa.Array, unit: str) -> pa.Array:
    step = pa.scalar(1_000_000_000 // UNIT_PER_S[unit], pa.int64())
    epoch = pc.divide(ns, step)
    require(pc.all(pc.equal(pc.multiply(epoch, step), ns)).as_py() is not False,
            f"A timestamp has digits below 1 {unit}, pass a finer --ts-unit")
    return epoch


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
            return to_epoch(pc.add(pc.cast(base, pa.int64()), frac_ns), unit)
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
        return to_epoch(pc.cast(pc.cast(col, pa.timestamp("ns")), pa.int64()), unit)
    raise SystemExit(f"Cannot turn column {spec!r} of type {col.type} into an epoch")


def normalize(tbl: pa.Table, ts_spec: Optional[str] = None, fmt: Optional[str] = None, unit: str = "s") -> pa.Table:
    """Map every column to int64, float64 or string so all engines store the same values. The
    column `ts_spec` moves to the end as ts."""
    drop = {ts_spec} if ts_spec in tbl.column_names else set(ts_spec.split("+")) if ts_spec else set()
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
            col = to_epoch(pc.cast(pc.cast(col, pa.timestamp("ns")), pa.int64()), unit)
        elif pa.types.is_date(t):
            col = pc.cast(pc.cast(col, pa.date32()), pa.int32()).cast(pa.int64())
        elif pa.types.is_string(t) or pa.types.is_large_string(t) or pa.types.is_null(t):
            col = pc.cast(col, pa.string())
        else:
            col = pc.cast(col, pa.string())
        cols.append(col)
        names.append(sanitize(name))
    if ts_spec:
        cols.append(build_ts_column(tbl, ts_spec, fmt, unit))
        names.append("ts")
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


GHARCHIVE_SCHEMA = pa.schema([
    ("id", pa.int64()), ("type", pa.string()), ("ts", pa.int64()), ("actor_id", pa.int64()), ("repo_id", pa.int64()),
    ("repo_name", pa.string()), ("org_id", pa.int64()), ("action", pa.string()), ("ref_type", pa.string()),
    ("push_commits", pa.int64())])


def read_events(path: Path) -> pa.Table:
    """Ten fields of each GitHub Archive event. User names and message texts stay out."""
    rows = []
    with gzip.open(path, "rt", encoding="utf-8") as f:
        for line in f:
            e = json.loads(line)
            payload = e["payload"]
            ts = int(datetime.fromisoformat(e["created_at"].replace("Z", "+00:00")).timestamp())
            rows.append((int(e["id"]), e["type"], ts, e["actor"]["id"], e["repo"]["id"], e["repo"]["name"],
                         e.get("org", {}).get("id"), payload.get("action"), payload.get("ref_type"), payload.get("size")))
    return pa.table([pa.array(c, t) for c, t in zip(zip(*rows), GHARCHIVE_SCHEMA.types)], schema=GHARCHIVE_SCHEMA)


def tpch_tables(scale: float, data_dir: Path, work: Path) -> Iterator[tuple[str, pa.Table]]:
    path = work / "dbgen.duckdb"
    conn = duckdb.connect(str(path), config={"extension_directory": str(data_dir / "duckdb_extensions")})
    conn.execute("INSTALL tpch")
    conn.execute("LOAD tpch")
    conn.execute(f"CALL dbgen(sf = {scale})")
    for (name,) in conn.execute("SHOW TABLES").fetchall():
        for batch in conn.sql(f"SELECT * FROM {name}").to_arrow_reader(1 << 20):
            yield name, normalize(pa.Table.from_batches([batch]))
    conn.close()
    path.unlink()


def read_tables(args, cfg: dict, files: list[Path], work: Path) -> Iterator[tuple[str, pa.Table]]:
    """Yield the normalized rows of the preset in source order, as (table name, part of the table)."""
    if args.preset == "tpch":
        yield from tpch_tables(args.scale, args.data_dir, work)
    elif args.preset == "clickbench":
        for path in files:
            source = pq.ParquetFile(path)
            for i in range(source.num_row_groups):
                yield "hits", normalize(source.read_row_group(i))
    elif args.preset == "gharchive":
        for path in files:
            yield "events", read_events(path)
    else:
        for path in files:
            yield cfg["table"], normalize(read_source(path, args.delimiter), cfg["ts_col"], args.ts_format, cfg["ts_unit"])


def write_tables(tables: Iterator[tuple[str, pa.Table]], limit: Optional[int], parquet_dir: Path) -> tuple[list[dict], float]:
    """Write one Parquet file per table. It is the storage baseline and the input of every load."""
    parquet_dir.mkdir()
    writers: dict[str, pq.ParquetWriter] = {}
    rows: dict[str, int] = {}
    seconds = 0.0
    options = dict(PARQUET_OPTIONS)
    group = options.pop("row_group_size")
    for name, part in tables:
        if limit is not None:
            part = part.slice(0, max(0, limit - rows.get(name, 0)))
        t0 = time.perf_counter()
        if name not in writers:
            writers[name] = pq.ParquetWriter(parquet_dir / f"{name}.parquet", part.schema, **options)
        if part.num_rows:
            writers[name].write_table(part, row_group_size=group)
        seconds += time.perf_counter() - t0
        rows[name] = rows.get(name, 0) + part.num_rows
    t0 = time.perf_counter()
    for writer in writers.values():
        writer.close()
    seconds += time.perf_counter() - t0
    require(rows and all(rows.values()), f"A table has no rows: {rows}")
    return [{"name": name, "rows": n, "parquet": str(parquet_dir / f"{name}.parquet"),
             "columns": [[f.name, sql_type(f.type)] for f in pq.read_schema(parquet_dir / f"{name}.parquet")]}
            for name, n in rows.items()], seconds * 1000.0


def write_stream(table: dict, path: Path) -> None:
    """Pack a table for `squishdb import-bin`. Adds the SHA-256 of the stream, which identifies the
    dataset, and of its rows, which `squishdb export-bin` must return bit for bit."""
    code = {"INTEGER": COL_INT, "REAL": COL_REAL, "TEXT": COL_TEXT}
    columns = [(name, code[t], False, False) for name, t in table["columns"]]
    whole, stored = hashlib.sha256(), hashlib.sha256()
    with open(path, "wb") as f:
        def write(data, *digests):
            f.write(data)
            for digest in digests:
                digest.update(data)

        write(pack_header(table["name"], columns), whole)
        write(struct.pack("<Q", table["rows"]), whole, stored)
        for batch in pq.ParquetFile(table["parquet"]).iter_batches(LOAD_BATCH_ROWS):
            write(pack_rows(columns, zip(*(c.to_pylist() for c in batch.columns))), whole, stored)
    table.update(stream=str(path), sha256=whole.hexdigest(), rows_sha256=stored.hexdigest())


# ---------------------------------------------------------------------------
# Engines
# ---------------------------------------------------------------------------

def run_peak_rss(cmd: list[str], stdin: BinaryIO) -> tuple[float, int]:
    """Run `cmd` and return (seconds, peak RSS in bytes)."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, stdin=stdin, stdout=subprocess.DEVNULL)
    if os.name == "nt":
        proc.wait()
        seconds = time.perf_counter() - t0
        # The handle stays readable after exit, and the peak counter survives with it.
        peak = windows_peak_rss(int(proc._handle))
    else:
        _, status, usage = os.wait4(proc.pid, 0)
        seconds = time.perf_counter() - t0
        proc.returncode = os.waitstatus_to_exitcode(status)
        peak = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    require(proc.returncode == 0, f"{cmd} exited with {proc.returncode}")
    return seconds, peak


def load(engine: str, path: Path, tables: list[dict]) -> dict:
    """Load every table into a new file. The Parquet file is ready, so it only has a write time."""
    for suffix in ("", "-wal", ".wal", ".lock"):
        Path(f"{path}{suffix}").unlink(missing_ok=True)
    if engine != "squishdb":
        record = run_worker("load", engine=engine, path=str(path), tables=tables)
        record.pop("process_ms")
    else:
        seconds, peak = 0.0, 0
        for table in tables:
            with open(table["stream"], "rb") as stream:
                s, rss = run_peak_rss([SQUISH_BIN, "import-bin", str(path), PROFILE], stdin=stream)
            seconds, peak = seconds + s, max(peak, rss)
        record = {"load_ms": seconds * 1000.0, "peak_rss_bytes": peak}
    record["file_bytes"] = sum(p.stat().st_size for p in (Path(f"{path}{s}") for s in ("", "-wal", ".wal")) if p.exists())
    return record


def check_stored_rows(path: Path, table: dict) -> dict:
    digest = hashlib.sha256()
    with subprocess.Popen([SQUISH_BIN, "export-bin", str(path), table["name"]], stdout=subprocess.PIPE) as proc:
        for chunk in iter(lambda: proc.stdout.read(1 << 20), b""):
            digest.update(chunk)
    require(proc.returncode == 0 and digest.hexdigest() == table["rows_sha256"],
            f"{table['name']}: SquishDB does not return the loaded rows bit for bit")
    names = [name for name, _ in table["columns"]]
    return {"name": f"stored rows of {table['name']}", "engine": "squishdb", "reference": "loaded rows",
            "rows": table["rows"], "exact_columns": names, "tolerance_columns": [], "order_checked": True}


# ---------------------------------------------------------------------------
# Queries
# ---------------------------------------------------------------------------

def norm_result(rows: list) -> list:
    """Rows as tuples, with NaN as None because SQLite stores NaN as NULL."""
    return [tuple(None if isinstance(x, float) and math.isnan(x) else x for x in row) for row in rows]


def is_ordered(sql: str) -> bool:
    """True if the outer query has an ORDER BY. Every such query here has a total order."""
    return sql.rfind(" ORDER BY ") > sql.rfind(" FROM ")


def compare(query, engine: str, reference: dict, rows: list) -> dict:
    columns = reference["columns"]
    approx = [c for c in columns if c in query.approx or re.match(r"(SUM|AVG)\(", c)]
    ordered = is_ordered(query.sql)
    verify_result(query.name, columns, norm_result(reference["rows"]), norm_result(rows), ordered=ordered,
                  approx=approx, engine=engine)
    return {"name": query.name, "engine": engine, "reference": "sqlite", "rows": len(rows),
            "exact_columns": [c for c in columns if c not in approx], "tolerance_columns": approx,
            "order_checked": ordered}


def run_query(query, paths: dict, size: dict, timeout: float, checks: list) -> dict:
    """Check one query in every engine, then time it. Returns its record for the report."""
    sql = {engine: dialect(query.sql, engine) for engine in ENGINES}
    record: dict[str, Any] = {"name": query.name, "kind": query.kind, "rewrites": query.rewrites}
    record.update({"sql_source": query.source} if query.source else {"sql": sql})

    if query.unsupported:
        got = run_worker("result", engine="squishdb", path=paths["squishdb"], sql=sql["squishdb"], timeout=timeout)
        require("error" in got, f"{query.name}: SquishDB now runs this SQL, so remove `unsupported` in real_presets.py")
        error = got["error"].removeprefix("ValueError: ").replace(sql["squishdb"] + ": ", "")
        return {**record, "status": {"squishdb": "unsupported"}, "missing": query.unsupported, "error": error}

    def result(engine):
        try:
            return run_worker("result", engine=engine, path=paths[engine], sql=sql[engine], timeout=timeout)
        except subprocess.TimeoutExpired:
            return "timeout"
        except RuntimeError as exc:
            # Rust aborts with this message. The Linux kernel kills the process instead.
            if re.search(r"exit code -9:|memory allocation of \d+ bytes failed", str(exc)):
                return "out of memory"
            raise

    results, status = {}, {}
    with ThreadPoolExecutor() as pool:  # the checks are not timed, so the engines may overlap
        answers = dict(zip(ENGINES, pool.map(result, ENGINES)))
    for engine, got in answers.items():
        if isinstance(got, str):
            status[engine] = got
            continue
        require("error" not in got, f"{query.name} failed in {engine}: {got.get('error')}")
        results[engine], status[engine] = got, "verified"
    require("sqlite" in results, f"{query.name}: {status.get('sqlite')} in SQLite after at most {timeout:g} s, so nothing can check the others")
    for engine in results:
        if engine != "sqlite":
            checks.append(compare(query, engine, results["sqlite"], results[engine]["rows"]))
    n = len(results["sqlite"]["rows"])
    targets = {engine: (engine, paths[engine]) for engine in results}
    latency = measure_queries(targets, [sql], [[sql] * size["samples"]] * size["rounds"])
    for engine, timed in latency["engines"].items():
        require(timed["rows"]["samples"] == [n * size["samples"]] * size["rounds"],
                f"{query.name}: the timed runs of {engine} returned another number of rows")
    return {**record, "status": status, "timeout_s": timeout, "result_rows": n, "latency": latency}


def preset_queries(args, cfg: dict, tables: list[dict]) -> tuple[list, list[dict]]:
    """The queries of the preset and the source record of a downloaded query file."""
    if args.preset == "tpch":
        return TPCH_QUERIES, []
    if args.preset == "gharchive":
        return GHARCHIVE_QUERIES, []
    if args.preset == "clickbench":
        path, record = fetch(CLICKBENCH_QUERIES, args.data_dir)
        return clickbench_queries(path.read_text(encoding="utf-8")), [record]
    table = tables[0]
    data = pq.read_table(table["parquet"], columns=["ts", *([cfg["eq_col"]] if cfg.get("eq_col") else [])])
    ts = pc.drop_null(data["ts"])
    require(len(ts) and pc.min(ts).as_py() >= 0, "Timestamps are missing or before 1970, check --ts-col and --ts-format")
    # Quantiles, because one wrong timestamp in the source would stretch a range of the whole span.
    lo, hi = (x.as_py() for x in pc.quantile(ts, [0.4, 0.4 + 1 / 12], interpolation="lower"))
    value = None
    if cfg.get("eq_col"):
        counts = sorted((-c["counts"], c["values"]) for c in pc.value_counts(pc.drop_null(data[cfg["eq_col"]])).to_pylist())
        value = counts[min(1, len(counts) - 1)][1]  # the second most common, so most rows do not match
    return time_series_queries(cfg, table["name"], lo, hi, value), []


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------

def parse_args(argv):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--preset", choices=PRESETS, required=True)
    ap.add_argument("--scale", type=float, help="clickbench: files, gharchive: hours, tpch: scale factor (0.1)")
    ap.add_argument("--file", type=Path, help="local source file instead of the download, required for ticks")
    ap.add_argument("--fixture", action="store_true", help="small invented data, for tests")
    ap.add_argument("--limit", type=int, help="only the first N rows of each table, never published")
    ap.add_argument("--timeout", type=float, default=120, help="seconds for one query in the check")
    ap.add_argument("--data-dir", type=Path, default=BENCH_DIR / "data", help="where downloads stay")
    ap.add_argument("--out", type=Path, help="report path")
    ap.add_argument("--ts-col", help="timestamp column, or DATE+TIME to join two columns")
    ap.add_argument("--ts-format", help="strptime format for string timestamps")
    ap.add_argument("--ts-unit", choices=sorted(UNIT_PER_S))
    ap.add_argument("--value-col")
    ap.add_argument("--delimiter", default=",", help="CSV delimiter, or 'tab'")
    args = ap.parse_args(argv)
    default = PRESETS[args.preset].get("scale", 1)
    args.scale = default if args.scale is None else args.scale
    if args.preset == "ticks" and not (args.file or args.fixture):
        ap.error("--preset ticks needs --file")
    if args.preset == "tpch" and args.file:
        ap.error("--preset tpch generates its tables, so --file does not apply")
    if args.scale <= 0 or (args.preset in ("clickbench", "gharchive") and not args.scale.is_integer()):
        ap.error("--scale must be a positive whole number, or any positive number for tpch")
    if args.scale != default and args.preset not in ("clickbench", "gharchive", "tpch"):
        ap.error(f"--preset {args.preset} has no --scale")
    if args.preset == "clickbench" and args.scale > 100:
        ap.error("ClickBench has 100 files")
    if args.limit is not None and args.limit <= 0:
        ap.error("--limit must be positive")
    return args


def main(argv=None) -> None:
    args = parse_args(argv)
    if not Path(SQUISH_BIN).exists():
        sys.exit(f"{SQUISH_BIN} not found. Run: cargo build --release")
    cfg = dict(PRESETS[args.preset])
    for key in ("ts_col", "ts_unit", "value_col"):
        if getattr(args, key):
            cfg[key] = getattr(args, key)
    if cfg.get("value_col"):
        cfg["value_col"] = sanitize(cfg["value_col"])
    mode = "fixture" if args.fixture else "partial" if args.limit else "full"
    size = SMALL_RUN if mode != "full" else {**{k: cfg[k] for k in ("rounds", "samples")}, "load_rounds": LOAD_ROUNDS}
    if args.fixture and args.preset == "tpch":
        args.scale = FIXTURE_TPCH_SCALE
    out = args.out or BENCH_DIR / f"real_{args.preset}{'' if mode == 'full' else '_' + mode}_results.json"
    out.unlink(missing_ok=True)  # a failed run must not leave an older report behind
    scale = f" --scale {args.scale:g}" if args.scale != cfg.get("scale", 1) else ""
    run = {**run_settings(mode), "command": f"python3 benchmarks/real_world.py --preset {args.preset}{scale}",
           "sizes": size, "timeout_s": args.timeout}
    checks: list[dict] = []

    with tempfile.TemporaryDirectory(prefix="squish_real_") as tmp:
        work = Path(tmp)
        if args.fixture and args.preset != "tpch":
            args.file = write_fixture(args.preset, work)
        if args.file:
            fetched = [(args.file, {"url": None, "file": args.file.name, **file_record(args.file), "pinned": False})]
        else:
            fetched = [fetch(source, args.data_dir) for source in preset_sources(args.preset, args.scale)]
        files, sources = [f for f, _ in fetched], [r for _, r in fetched]

        print("Converting the source to Parquet and to the SquishDB import stream", flush=True)
        tables, parquet_ms = write_tables(read_tables(args, cfg, files, work), args.limit, work / "parquet")
        for table in tables:
            write_stream(table, work / f"{table['name']}.stream")
        queries, query_sources = preset_queries(args, cfg, tables)

        paths = {"sqlite": str(work / "data.sqlite"), "duckdb": str(work / "data.duckdb"),
                 "parquet": str(work / "parquet"), "squishdb": str(work / "data.sqdb")}
        loads: dict[str, list[dict]] = {engine: [] for engine in ENGINES}
        parquet_bytes = sum(Path(t["parquet"]).stat().st_size for t in tables)
        loads["parquet"].append({"load_ms": parquet_ms, "file_bytes": parquet_bytes})
        for names in alternate(("sqlite", "duckdb", "squishdb"), size["load_rounds"]):
            for engine in names:
                print(f"Loading {engine}", flush=True)
                loads[engine].append(load(engine, Path(paths[engine]), tables))
        for table in tables:
            Path(table["stream"]).unlink()
            checks.append(check_stored_rows(Path(paths["squishdb"]), table))
            for engine in ENGINES:
                got = run_worker("result", engine=engine, path=paths[engine], sql=f"SELECT COUNT(*) FROM {table['name']}")
                require(got.get("rows") == [[table["rows"]]], f"{engine} has {got} rows in {table['name']}, expected {table['rows']}")

        results = []
        for i, query in enumerate(queries, start=1):
            print(f"[{i}/{len(queries)}] {query.name}", flush=True)
            results.append(run_query(query, paths, size, args.timeout, checks))

    sizes = {engine: runs[-1]["file_bytes"] for engine, runs in loads.items()}
    report = {
        "verified": True,  # every check above raises on a mismatch
        "run": run,
        "preset": args.preset,
        "dataset": {
            **{k: cfg[k] for k in ("dataset", "licence", "schema_mapping")},
            "selection": cfg["selection"].format(scale=f"{args.scale:g}"),
            "data_kind": "generated" if args.fixture else "local" if args.file else cfg["data_kind"],
            "disclaimer": cfg.get("disclaimer"), "scale": args.scale, "limit": args.limit,
            "sources": sources + query_sources,
            "tables": [{k: t[k] for k in ("name", "rows", "columns", "sha256")} for t in tables],
        },
        "sizes_bytes": sizes,
        "bytes_divided_by_squishdb_bytes": {engine: b / sizes["squishdb"] for engine, b in sizes.items()},
        "squish_profile": PROFILE,
        "parquet_options": PARQUET_OPTIONS,
        "load": {engine: {k: series([r[k] for r in runs]) for k in runs[0]} for engine, runs in loads.items()},
        "queries": results,
        "checks": checks,
    }
    with open(out, "w", encoding="utf-8", newline="\n") as f:
        json.dump(report, f, indent=2)
    print_report(report)
    print(f"\nEvery result matches SQLite. Floating-point SUM and AVG may differ by {TOLERANCE_LABEL}.\nWrote {out}")


def print_report(r: dict) -> None:
    rows = sum(t["rows"] for t in r["dataset"]["tables"])
    print(f"\n{r['preset']}: {rows:,} rows, {r['dataset']['data_kind']} data, {r['run']['mode']} run")
    for engine, record in r["load"].items():
        rss = record.get("peak_rss_bytes")
        print(f"  {engine:9s} {r['sizes_bytes'][engine]:>14,} bytes ({r['bytes_divided_by_squishdb_bytes'][engine]:.2f}x "
              f"SquishDB) | load {record['load_ms']['summary']['median'] / 1000:.2f} s"
              + (f" | peak RSS {rss['summary']['median'] / 2**20:,.0f} MiB" if rss else ""))
    print("  Median ms, warm: " + ", ".join(ENGINES))
    for q in r["queries"]:
        cells = []
        for engine in ENGINES:
            timed = q.get("latency", {}).get("engines", {}).get(engine)
            cells.append(f"{timed['warm_query_ms']['summary']['median']:,.2f}" if timed else q["status"].get(engine, "-"))
        print(f"  {q['name']:45s} " + " ".join(f"{c:>12s}" for c in cells))


if __name__ == "__main__":
    try:
        main()
    except (ResultMismatch, ValueError) as exc:
        sys.exit(str(exc))
