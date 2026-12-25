# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [80b19061bce169e2762ace85d7330126bfd65e43](https://github.com/F1nnD3v/squishdb/tree/80b19061bce169e2762ace85d7330126bfd65e43). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: Intel(R) Xeon(R) Processor @ 2.10GHz, 4 logical cores, Linux-6.18.44-fc-v5705-x86_64-with-glibc2.39, 2026-12-25T01:32:26+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-25, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.63 s | 159 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.38 s | 151 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.16 s | n/a |
| SquishDB | 4,614,295 |  | 0.94 s | 92 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 24.08 | **1.77** | 6.78 | 4.75 | 26 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 20.86 | **2.30** | 6.77 | 2.89 | 26 MiB |
| the same time range, BETWEEN | filter | 20.57 | **2.23** | 6.80 | 2.70 | 26 MiB |
| GROUP BY carrier | grouped aggregate | 118.76 | **3.02** | 8.74 | 4.57 | 26 MiB |
| GROUP BY tailnum | grouped aggregate | 215.11 | **5.24** | 13.23 | 33.40 | 28 MiB |
| 86400 s time buckets | time bucket | 105.53 | **6.00** | 14.87 | 10.06 | 26 MiB |
| text equality on dest | filter | 20.94 | **2.27** | 7.38 | 4.66 | 26 MiB |
