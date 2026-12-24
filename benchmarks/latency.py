"""
Latency samples, percentiles, peak memory and run settings for the benchmark reports.

The benchmark process calls measure_queries() and measure_ingest(). Both start this file again as
a worker process for one engine at a time, so that peak memory belongs to that engine and the
generated rows of the benchmark process do not count. docs/BENCHMARKS.md describes the timing
boundaries and the report format.
"""

import hashlib
import inspect
import json
import math
import os
import platform
import re
import statistics
import subprocess
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

QUANTILE_METHOD = "linear interpolation between order statistics (Hyndman-Fan type 7)"
PERCENTILES = (95, 99)
MIN_TAIL_SAMPLES = 10  # p95 needs 200 samples and p99 needs 1,000
LOAD_BATCH_ROWS = 16_384

CACHE_CONDITIONS = {
    "warm_connection": {
        "measured": True,
        "series": ["warm_query_ms", "warm_execute_ms"],
        "meaning": "The connection has already run the warmup queries.",
    },
    "fresh_process": {
        "measured": True,
        "series": ["open_ms", "open_and_first_query_ms"],
        "meaning": "The first query of a new process. The run has just written the file and does not "
                   "empty the OS file cache, so the file is probably still in memory.",
    },
    "cold_os_cache": {
        "measured": False,
        "meaning": "Not measured. Emptying the OS file cache needs administrator rights.",
    },
}


def require(condition, message):
    """Unlike `assert`, this also stops the run under `python -O`."""
    if not condition:
        raise ValueError(message)


# ---------------------------------------------------------------------------
# Statistics
# ---------------------------------------------------------------------------

def summarize(samples):
    """Summary in the unit of the samples. A percentile is None unless at least
    MIN_TAIL_SAMPLES samples are expected above it, and an empty list has no statistics."""
    for s in samples:
        require(type(s) in (int, float) and math.isfinite(s) and s >= 0, f"Invalid sample {s!r}")
    n = len(samples)
    cuts = statistics.quantiles(samples, n=100, method="inclusive") if n > 1 else []
    return {
        "n": n,
        "min": min(samples, default=None),
        "median": statistics.median(samples) if samples else None,
        **{f"p{p}": cuts[p - 1] if n * (100 - p) >= 100 * MIN_TAIL_SAMPLES else None for p in PERCENTILES},
        "max": max(samples, default=None),
    }


def series(samples):
    return {"samples": samples, "summary": summarize(samples)}


def check_series(report, where="report"):
    """Reject a report whose summaries do not follow from its raw samples."""
    if isinstance(report, dict) and "samples" in report and "summary" in report:
        require(report["samples"], f"{where} has no samples")
        require(report["summary"] == summarize(report["samples"]),
                f"{where}: the summary does not match the raw samples. Rerun the benchmark.")
    elif isinstance(report, (dict, list)):
        for key, value in report.items() if isinstance(report, dict) else enumerate(report):
            check_series(value, f"{where}.{key}")


# ---------------------------------------------------------------------------
# Run settings
# ---------------------------------------------------------------------------

def command_output(*cmd):
    try:
        return subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def cpu_name():
    if os.name == "nt":
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
            return winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    if sys.platform == "darwin":
        return command_output("sysctl", "-n", "machdep.cpu.brand_string")
    with open("/proc/cpuinfo", encoding="utf-8") as f:
        names = re.findall(r"^model name\s*:\s*(.+)$", f.read(), re.MULTILINE)
    return names[0] if names else platform.machine()


def ram_bytes():
    if os.name == "nt":
        import ctypes
        kib = ctypes.c_ulonglong()
        if not ctypes.windll.kernel32.GetPhysicallyInstalledSystemMemory(ctypes.byref(kib)):
            return None
        return kib.value * 1024
    return os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES")


def run_settings(mode):
    """Everything a reader needs to repeat the run or to judge if two runs compare."""
    status = command_output("git", "status", "--porcelain", "--untracked-files=no")
    return {
        "mode": mode,
        "started_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "commit": command_output("git", "rev-parse", "HEAD"),
        "uncommitted_changes": None if status is None else bool(status),
        "hardware": {"cpu": cpu_name(), "logical_cores": os.cpu_count(), "ram_bytes": ram_bytes()},
        "os": platform.platform(),
        "versions": {"python": platform.python_version(), "rustc": command_output("rustc", "--version")},
        "quantiles": {"method": QUANTILE_METHOD, "min_samples_above_percentile": MIN_TAIL_SAMPLES},
        "cache_conditions": CACHE_CONDITIONS,
    }


def dataset_info(generator, rows, stream):
    """Identify generated rows. The seed comes from the source, and the hash covers every value."""
    return {
        "generator": generator.__name__,
        "seed": int(re.search(r"Random\((\d+)\)", inspect.getsource(generator))[1]),
        "rows": rows,
        "sha256": hashlib.sha256(stream).hexdigest(),
    }


# ---------------------------------------------------------------------------
# Worker process, one engine
# ---------------------------------------------------------------------------

def windows_peak_rss(handle=-1):
    """Peak working set of a process. The default handle is the current process."""
    import ctypes
    from ctypes import wintypes

    class Counters(ctypes.Structure):
        _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
            (n, ctypes.c_size_t) for n in ("peak_rss", "b", "c", "d", "e", "f", "g", "h")
        ]

    c = Counters(cb=ctypes.sizeof(Counters))
    fn = ctypes.windll.kernel32.K32GetProcessMemoryInfo
    fn.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
    if not fn(handle, ctypes.byref(c), c.cb):
        raise ctypes.WinError()
    return c.peak_rss


def own_peak_rss():
    if os.name == "nt":
        return windows_peak_rss()
    if sys.platform == "linux":
        # ru_maxrss would start at the size of the parent process, VmHWM starts at zero.
        with open("/proc/self/status", encoding="utf-8") as f:
            return int(re.search(r"VmHWM:\s*(\d+) kB", f.read())[1]) * 1024
    import resource
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss * (1 if sys.platform == "darwin" else 1024)


def ms_since(t0):
    return (time.perf_counter_ns() - t0) / 1e6


def time_queries(execute, fetch, queries):
    """Time each query from its SQL text to its rows as Python tuples. Returns the full times,
    the part spent in execute(), both in milliseconds, and the number of rows."""
    total, executed, rows = [], [], 0
    for sql in queries:
        t0 = time.perf_counter_ns()
        result = execute(sql)
        t1 = time.perf_counter_ns()
        got = fetch(result)
        t2 = time.perf_counter_ns()
        total.append((t2 - t0) / 1e6)
        executed.append((t1 - t0) / 1e6)
        rows += len(got)
        del result, got  # outside the next timed region
    return total, executed, rows


def open_engine(engine, path):
    """Open a file read-only. Returns the connection, its execute and fetch steps, a function that
    reads the settings, the peak memory before the open and the open time."""
    if engine == "sqlite":
        import sqlite3
        rss_before = own_peak_rss()
        t0 = time.perf_counter_ns()
        # No statement cache, because the SquishDB binding parses the SQL text of every call too.
        conn = sqlite3.connect(Path(path).as_uri() + "?mode=ro", uri=True, cached_statements=0,
                               isolation_level=None)
        # One read transaction per connection. SquishDB locks the file once per open handle, and without
        # this SQLite locks it again for every query.
        conn.execute("BEGIN")
        open_ms = ms_since(t0)

        def settings():
            pragma = {name: conn.execute(f"PRAGMA {name}").fetchone()[0]
                      for name in ("cache_size", "page_size", "journal_mode")}
            return {"version": sqlite3.sqlite_version, "workers": 1,
                    "read_transaction": "one per connection", **pragma}

        execute, fetch = conn.execute, lambda cursor: cursor.fetchall()
    elif engine in ("duckdb", "parquet"):
        import duckdb
        rss_before = own_peak_rss()
        t0 = time.perf_counter_ns()
        if engine == "duckdb":
            conn = duckdb.connect(path, read_only=True)
        else:  # a directory with one Parquet file per table, queried by DuckDB
            conn = duckdb.connect()
            for file in sorted(Path(path).glob("*.parquet")):
                conn.execute(f"CREATE VIEW {file.stem} AS SELECT * FROM read_parquet('{sql_path(file)}')")
        open_ms = ms_since(t0)

        def settings():
            workers, memory = conn.execute(
                "SELECT current_setting('threads'), current_setting('memory_limit')").fetchone()
            return {"version": duckdb.__version__, "query_engine": "DuckDB", "workers": workers, "memory_limit": memory}

        execute, fetch = conn.execute, lambda result: result.fetchall()
    else:
        import squishdb
        from squishdb import _ffi
        lib = _ffi.load_library()
        rss_before = own_peak_rss()
        t0 = time.perf_counter_ns()
        conn = squishdb.connect(path, read_only=True)
        open_ms = ms_since(t0)
        handle = conn._ensure_open()

        def settings():
            return {"version": squishdb.version(), "workers": conn.execute("PRAGMA threads").fetchall()[0][0]}

        # The two steps of Connection.execute, split so that execute() excludes the row conversion.
        def execute(sql):
            result = lib.squishdb_execute(handle, sql.encode("utf-8"))
            require(result, f"{sql}: {_ffi.last_error(lib)}")
            return result

        def fetch(result):
            return _ffi.extract_results(lib, result)[-1]["rows"]
    return conn, execute, fetch, settings, rss_before, open_ms


def sql_path(path):
    return Path(path).as_posix().replace("'", "''")


def query_worker(engine, path, warmup, queries):
    conn, execute, fetch, settings, rss_before, open_ms = open_engine(engine, path)
    first, _, _ = time_queries(execute, fetch, warmup[:1])
    time_queries(execute, fetch, warmup[1:])
    total, executed, rows = time_queries(execute, fetch, queries)
    peak = own_peak_rss()
    used = {**settings(), "read_only": True, "prepared_statements": False}
    conn.close()
    return {"settings": used, "open_ms": open_ms, "open_and_first_query_ms": open_ms + first[0],
            "warm_query_ms": total, "warm_execute_ms": executed, "rows": rows,
            "rss_before_open_bytes": rss_before, "peak_rss_bytes": peak}


def result_worker(engine, path, sql):
    """Rows of one untimed query for the result checks, or the error message of the engine."""
    conn, execute, fetch, *_ = open_engine(engine, path)
    try:
        result = execute(sql)
        # Only the reference engine names the columns.
        columns = [d[0] for d in result.description] if engine == "sqlite" else None
        return {"columns": columns, "rows": fetch(result)}
    except Exception as exc:  # each engine has its own exception types
        return {"error": f"{type(exc).__name__}: {exc}"}
    finally:
        conn.close()


def load_worker(engine, path, tables):
    """Load tables from Parquet files into a new SQLite or DuckDB file."""
    load_ns = 0
    if engine == "sqlite":
        import sqlite3
        import pyarrow.parquet as pq
        conn = sqlite3.connect(path)
        for table in tables:
            conn.execute(f"CREATE TABLE {table['name']} ({', '.join(' '.join(c) for c in table['columns'])})")
            insert = f"INSERT INTO {table['name']} VALUES ({', '.join('?' * len(table['columns']))})"
            for batch in pq.ParquetFile(table["parquet"]).iter_batches(LOAD_BATCH_ROWS):
                rows = list(zip(*(column.to_pylist() for column in batch.columns)))
                t0 = time.perf_counter_ns()
                conn.executemany(insert, rows)
                load_ns += time.perf_counter_ns() - t0
        t0 = time.perf_counter_ns()
        conn.commit()
        conn.execute("VACUUM")
        conn.close()
    else:
        import duckdb
        t0 = time.perf_counter_ns()
        conn = duckdb.connect(path)
        for table in tables:
            conn.execute(f"CREATE TABLE {table['name']} AS "
                         f"SELECT * FROM read_parquet('{sql_path(table['parquet'])}')")
        conn.execute("CHECKPOINT")
        conn.close()
    load_ns += time.perf_counter_ns() - t0
    return {"load_ms": load_ns / 1e6, "peak_rss_bytes": own_peak_rss()}


def command_worker(engine, cmd, stdin):
    """Run a command. Linux starts its peak memory at the size of the parent process, so the parent
    is this small worker and not the benchmark process with its Arrow tables."""
    with open(stdin, "rb") as f:
        t0 = time.perf_counter()
        proc = subprocess.Popen(cmd, stdin=f, stdout=subprocess.DEVNULL)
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
    return {"seconds": seconds, "peak_rss_bytes": peak}


def ingest_worker(engine, path, table, rows, batch_rows):
    """Insert generated orders in durable transactions, then run one checkpoint. Automatic
    checkpoints are off, so the WAL holds every row until then."""
    from compare_sqlite import TYPE_SQL, gen_ecommerce

    columns, data = gen_ecommerce(rows)
    batches = [data[i:i + batch_rows] for i in range(0, rows, batch_rows)]
    ddl = f"CREATE TABLE {table} (" + ", ".join(
        f"{c} {TYPE_SQL[t]}" + (" PRIMARY KEY" if pk else "") for c, t, pk, _ in columns) + ")"
    convert_ms = []

    if engine == "sqlite":
        import sqlite3
        rss_before = own_peak_rss()
        conn = sqlite3.connect(path, isolation_level=None)
        journal = conn.execute("PRAGMA journal_mode = WAL").fetchone()[0]
        conn.execute("PRAGMA synchronous = FULL")
        conn.execute("PRAGMA wal_autocheckpoint = 0")
        settings = {"version": sqlite3.sqlite_version, "workers": 1, "journal_mode": journal,
                    "synchronous": conn.execute("PRAGMA synchronous").fetchone()[0],
                    "wal_autocheckpoint": conn.execute("PRAGMA wal_autocheckpoint").fetchone()[0]}
        conn.execute(ddl)
        insert = f"INSERT INTO {table} VALUES ({', '.join('?' * len(columns))})"

        def commit(batch):
            conn.execute("BEGIN")
            conn.executemany(insert, batch)
            conn.execute("COMMIT")

        def checkpoint():
            busy, _, _ = conn.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()
            require(busy == 0, "The SQLite checkpoint did not finish")
    else:
        import squishdb
        from squishdb import _ffi
        lib = _ffi.load_library()
        rss_before = own_peak_rss()
        options = {"compression": "balanced", "sync_wal": True, "auto_checkpoint_rows": rows + 1}
        conn = squishdb.connect(path, **options)
        settings = {"version": squishdb.version(), "workers": conn.execute("PRAGMA threads").fetchone()[0],
                    **options}
        conn.execute(ddl)
        handle = conn._ensure_open()

        # The steps of Connection.insert_batch, split to time the ctypes call per value on its own.
        def commit(batch):
            t0 = time.perf_counter_ns()
            native = lib.squishdb_batch_new(len(columns))
            try:
                for row in batch:
                    for value in row:
                        _ffi.push_value_to_batch(lib, native, value)
                convert_ms.append(ms_since(t0))
                conn.begin()
                inserted = lib.squishdb_insert_batch(handle, table.encode("utf-8"), native)
                require(inserted == len(batch), f"insert_batch: {_ffi.last_error(lib)}")
                conn.commit()
            finally:
                lib.squishdb_batch_free(native)

        checkpoint = conn.checkpoint

    wal = path + "-wal"
    commit_ms = []
    for batch in batches:
        t0 = time.perf_counter_ns()
        commit(batch)
        commit_ms.append(ms_since(t0))
    wal_bytes = os.path.getsize(wal)
    t0 = time.perf_counter_ns()
    checkpoint()
    checkpoint_ms = ms_since(t0)
    peak = own_peak_rss()
    wal_after = os.path.getsize(wal) if os.path.exists(wal) else 0
    conn.close()
    return {"settings": settings, "commit_ms": commit_ms, "convert_ms": convert_ms,
            "rows_per_s": rows / (sum(commit_ms) / 1000.0), "checkpoint_ms": checkpoint_ms,
            "wal_bytes": wal_bytes, "wal_bytes_after_checkpoint": wal_after,
            "file_bytes": os.path.getsize(path),
            "rss_before_open_bytes": rss_before, "peak_rss_bytes": peak}


# ---------------------------------------------------------------------------
# Benchmark process
# ---------------------------------------------------------------------------

def run_worker(task, *, timeout=None, **job):
    """Run one worker process and stop it after `timeout` seconds. process_ms covers it from start to
    exit, with the Python startup, the imports and the transport of the samples that the other times
    leave out."""
    env = {**os.environ,
           "SQUISHDB_LIB_PATH": os.path.join(ROOT, "target", "release"),
           "PYTHONPATH": os.path.join(ROOT, "bindings", "python")}
    t0 = time.perf_counter_ns()
    proc = subprocess.run([sys.executable, os.path.abspath(__file__), task], input=json.dumps(job),
                          capture_output=True, text=True, encoding="utf-8", env=env, timeout=timeout)
    process_ms = ms_since(t0)
    if proc.returncode:
        raise RuntimeError(f"{task} worker for {job['engine']} failed with exit code {proc.returncode}:\n{proc.stderr}")
    return {**json.loads(proc.stdout), "process_ms": process_ms}


def merge_runs(runs):
    """One record per engine. Every number of the single runs becomes a series in round order."""
    merged = {"settings": runs[0]["settings"]}
    for field in runs[0]:
        if field != "settings":
            values = [run[field] for run in runs]
            samples = [s for v in values for s in v] if isinstance(values[0], list) else values
            if samples:
                merged[field] = series(samples)
    return merged


def alternate(names, rounds):
    """Engine order per round, reversed every second round so that no engine always runs first."""
    return [list(names)[::-1 if i % 2 else 1] for i in range(rounds)]


def measure_queries(targets, warmup, rounds):
    """Run each round of queries once per target, in a new process each time. `targets` maps a
    name to its engine and file, `rounds` holds one list of queries per round. A query is a SQL text
    or a dict with one SQL text per name."""
    def texts(queries, name):
        return [q if isinstance(q, str) else q[name] for q in queries]

    order = alternate(targets, len(rounds))
    runs = {name: [] for name in targets}
    for names, queries in zip(order, rounds):
        for name in names:
            engine, path = targets[name]
            runs[name].append(run_worker("query", engine=engine, path=path, warmup=texts(warmup, name),
                                         queries=texts(queries, name)))
    return {
        "warmup_queries": len(warmup),
        "samples_per_round": [len(queries) for queries in rounds],
        "order": order,
        "engines": {name: merge_runs(r) for name, r in runs.items()},
    }


def measure_ingest(tmp, table, rows, batch_rows, rounds, check):
    """Time the same inserts into a new file per round and engine. `check(engine, path)` compares
    the stored rows afterwards, outside the timed regions."""
    order = alternate(("sqlite", "squish"), rounds)
    runs = {"sqlite": [], "squish": []}
    for i, names in enumerate(order):
        for name in names:
            path = os.path.join(tmp, f"{name}{i}.db")
            runs[name].append(run_worker("ingest", engine=name, path=path, table=table, rows=rows,
                                         batch_rows=batch_rows))
            check(name, path)
            os.remove(path)
    return {"batch_rows": batch_rows, "order": order, "engines": {name: merge_runs(r) for name, r in runs.items()}}


if __name__ == "__main__":
    worker = {"query": query_worker, "result": result_worker, "load": load_worker,
              "command": command_worker, "ingest": ingest_worker}[sys.argv[1]]
    json.dump(worker(**json.load(sys.stdin)), sys.stdout)
