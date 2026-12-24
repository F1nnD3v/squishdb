# Benchmarks

How to run the benchmarks, what each time includes, and how to read the report.

## Run on a new machine

You need Rust, Python 3.10 or newer, and `pyarrow`. The benchmark generates its own data and removes it afterwards.

```bash
git clone https://github.com/F1nnD3v/squishdb.git
cd squishdb
cargo build --release
python3 -m pip install pyarrow
```

A smoke run uses 1/20 of the rows and two rounds. It shows that everything works, and its times mean little. It writes `benchmarks/smoke_results.json`, which `update_charts.py` refuses.

```bash
python3 benchmarks/bench_v2.py --smoke
```

A full comparison needs an idle machine:

```bash
python3 benchmarks/compare_sqlite.py balanced
python3 benchmarks/compare_industry.py
python3 benchmarks/bench_v2.py
python3 benchmarks/update_charts.py --measure-throughput
```

The last command checks the reports, writes the numbers in the README, draws the charts, and copies the raw reports to `docs/benchmarks/`. Commit these files together. Git ignores the reports in `benchmarks/`.

To draw the published results again without measuring:

```bash
python3 benchmarks/update_charts.py --reports docs/benchmarks
```

## What the times include

`bench_v2.py` starts a new Python process for each engine and round. The process uses the `sqlite3` module or the SquishDB Python binding, so both engines run in-process. The engine order reverses every second round.

| Field | From | To |
|---|---|---|
| `warm_query_ms` | SQL text | All rows as Python tuples, after the warmup queries |
| `warm_execute_ms` | SQL text | The engine call returns. This is part of `warm_query_ms` |
| `open_ms` | Path | Open connection. SQLite reads the file only at the first query |
| `open_and_first_query_ms` | Path | All rows of the first query as Python tuples |
| `commit_ms` | 1,000 rows as Python tuples | The transaction is on disk |
| `convert_ms` | 1,000 rows as Python tuples | A native SquishDB batch. This is part of `commit_ms` |
| `checkpoint_ms` | WAL with all rows | Empty WAL, rows in the database file |
| `process_ms` | Process start | Process exit, with the Python startup, imports and the transport of the samples |

- Queries are unprepared in both engines. The SQLite statement cache is off, because SquishDB parses the SQL text on every call. SQLite inserts reuse one prepared statement.
- SQLite runs all queries of a process in one read transaction. SquishDB locks the file once per open handle. In autocommit mode SQLite locks it for every query, which raised an indexed lookup from about 7 to about 50 microseconds on a Windows 11 PC.
- `warm_execute_ms` differs between the engines. SquishDB returns after it has computed all rows, SQLite after the first row. Compare `warm_query_ms`.
- The SquishDB binding makes one `ctypes` call per value. SQLite converts values in C, where the benchmark cannot time them on their own.
- Inserts are durable in both engines. SQLite uses WAL mode with `synchronous = FULL`, SquishDB uses `sync_wal`. Automatic checkpoints are off, so the WAL size and the checkpoint cover every row.
- `peak_rss_bytes` is the peak memory of the whole process, with the Python interpreter. `rss_before_open_bytes` is the peak just before the engine opens the file.

The checks against SQLite run outside the timed regions. The timed runs only count rows.

## Cache conditions

- **Warm connection.** The connection has run 20 lookups or 3 `GROUP BY` queries before the first sample.
- **Fresh process.** The first query of a new process. The run has just written the file, so the OS file cache probably still holds it.
- **Cold OS cache.** Not measured. Emptying the OS file cache needs administrator rights. The report has `"measured": false` for it. Do not read the fresh-process times as cold-disk times.

## Percentiles

Percentiles use linear interpolation between order statistics, which is Hyndman-Fan type 7 and `statistics.quantiles(method="inclusive")` in Python. A percentile needs at least 10 expected samples above it, so p95 needs 200 samples and p99 needs 1,000. With fewer samples the report has `null` and the README has `n/a`. A full run has 1,000 lookups and 200 `GROUP BY` queries per engine. The samples of all rounds count together.

## Report format

`v2_results.json` has these sections:

- `verified` is `true` only if every result check passed. A run with a mismatch writes no report.
- `run` has the mode, start time, commit, hardware, OS, versions, quantile method, cache conditions and round sizes. `uncommitted_changes` tells if tracked files differed from the commit. The report does not name the disk, so add it when you publish insert times.
- `clustering` has a `dataset`, the file sizes and the load times per row order.
- `point_lookups` and `analytics` have a `dataset`, the SQL and a `latency` record.
- `ingest` has a `dataset`, the batch size, the engine order and one record per engine.

A `dataset` has the generator, its seed, the row count and a SHA-256 of the packed rows. Two runs with the same hash used the same data.

A `latency` record has `warmup_queries`, `samples_per_round`, the engine `order` of each round, and `engines`. Each engine has `settings` with its version, worker count and options. Each other field is a series:

```json
{"samples": [4.1, 4.3], "summary": {"n": 2, "min": 4.1, "median": 4.2, "p95": null, "p99": null, "max": 4.3}}
```

Samples are in round order. The field name ends in the unit, `_ms`, `_bytes` or `_per_s`. `rows` counts the returned rows per round. `update_charts.py` computes each summary again from the samples and rejects a report that does not match.

To add a workload, call `measure_queries()` in [benchmarks/latency.py](../benchmarks/latency.py) with the files and the SQL texts per round. To add an engine, add its open, execute and fetch calls to `query_worker()`.
