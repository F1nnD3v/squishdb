# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [923fb1f0f57635b3d9a876e94d2edfa668d08063](https://github.com/F1nnD3v/squishdb/tree/923fb1f0f57635b3d9a876e94d2edfa668d08063). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-26T18:46:39+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-26, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.69 s | 165 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.33 s | 154 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.16 s | n/a |
| SquishDB | 4,614,295 |  | 0.72 s | 66 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 39.39 | **1.28** | 4.68 | 2.35 | 30 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 34.35 | **1.40** | 3.84 | 1.59 | 30 MiB |
| the same time range, BETWEEN | filter | 32.74 | **1.37** | 3.78 | 1.59 | 30 MiB |
| GROUP BY carrier | grouped aggregate | 135.21 | **2.22** | 6.16 | 2.40 | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 232.49 | **4.03** | 8.75 | 5.92 | 34 MiB |
| 86400 s time buckets | time bucket | 133.42 | **4.76** | 10.05 | 5.10 | 31 MiB |
| text equality on dest | filter | 27.99 | **1.50** | 4.21 | 2.22 | 30 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [923fb1f0f57635b3d9a876e94d2edfa668d08063](https://github.com/F1nnD3v/squishdb/tree/923fb1f0f57635b3d9a876e94d2edfa668d08063). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-26T18:46:09+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-26, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 6.87 s | 206 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 0.85 s | 552 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 1.45 s | n/a |
| SquishDB | 33,767,085 |  | 2.78 s | 87 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 196.05 | 2.88 | 8.36 | **2.80** | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 177.10 | **1.21** | 14.94 | 3.40 | 32 MiB |
| the same time range, BETWEEN | filter | 169.95 | **1.20** | 15.01 | 3.38 | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 585.46 | **3.98** | 14.73 | 7.44 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 767.33 | **6.12** | 12.68 | 7.73 | 37 MiB |
| 3600 s time buckets | time bucket | 769.67 | 10.80 | 31.13 | **5.45** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 122.52 | **2.71** | 5.76 | 4.36 | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [923fb1f0f57635b3d9a876e94d2edfa668d08063](https://github.com/F1nnD3v/squishdb/tree/923fb1f0f57635b3d9a876e94d2edfa668d08063). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-26T18:46:24+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-26, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.73 s | 193 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.25 s | 137 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.25 s | n/a |
| SquishDB | 5,038,505 |  | 0.47 s | 60 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 80.99 | **3.64** | 9.06 | 5.99 | 36 MiB |
| sum of pushed commits | filter | 24.19 | **1.71** | 4.12 | 1.98 | 30 MiB |
| repository name search | filter | 29.45 | 8.08 | 31.44 | **5.46** | 40 MiB |
| events by type | grouped aggregate | 156.33 | **9.90** | 20.02 | 10.79 | 41 MiB |
| pull request and issue actions | grouped aggregate | 26.67 | 2.00 | 4.22 | **1.61** | 30 MiB |
| top repositories by events | grouped aggregate | 125.33 | **12.04** | 29.19 | 28.82 | 75 MiB |
| top repositories by stars | grouped aggregate | 18.98 | 5.37 | 12.76 | **2.53** | 41 MiB |
| events per minute | time bucket | 73.81 | 1.85 | 3.74 | **1.58** | 30 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [923fb1f0f57635b3d9a876e94d2edfa668d08063](https://github.com/F1nnD3v/squishdb/tree/923fb1f0f57635b3d9a876e94d2edfa668d08063). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-26T18:52:38+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-26, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-26, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 14.94 s | 453 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 2.88 s | 1,382 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 3.15 s | n/a |
| SquishDB | 63,156,827 |  | 11.78 s | 310 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 119.91 | 0.34 | 1.35 | **0.01** | 32 MiB |
| Q2 | filter | 205.79 | 0.59 | 2.50 | **0.38** | 33 MiB |
| Q3 | full scan | 228.03 | 1.18 | 4.37 | **0.79** | 33 MiB |
| Q4 | full scan | 163.94 | 1.22 | 3.96 | **1.15** | 33 MiB |
| Q5 | full scan | 207.34 | **3.73** | 8.21 | 8.07 | 39 MiB |
| Q6 | full scan | 344.33 | **1.99** | 7.65 | 6.58 | 39 MiB |
| Q7 | full scan | 179.41 | **0.46** | 1.41 | 0.48 | 32 MiB |
| Q8 | grouped aggregate | 207.29 | 0.89 | 3.06 | **0.49** | 33 MiB |
| Q9 | grouped aggregate | 326.66 | **5.08** | 10.15 | 10.01 | 41 MiB |
| Q10 | grouped aggregate | 451.69 | **8.78** | 20.77 | 11.80 | 44 MiB |
| Q11 | grouped aggregate | 197.68 | **1.97** | 5.11 | 2.35 | 34 MiB |
| Q12 | grouped aggregate | 201.44 | **2.17** | 6.01 | 2.54 | 36 MiB |
| Q13 | grouped aggregate | 226.37 | **3.06** | 7.61 | 5.79 | 41 MiB |
| Q14 | grouped aggregate | 233.56 | **4.42** | 10.99 | 9.22 | 44 MiB |
| Q15 | grouped aggregate | 235.80 | **3.83** | 10.07 | 7.24 | 42 MiB |
| Q16 | grouped aggregate | 266.34 | **4.41** | 8.89 | 8.02 | 45 MiB |
| Q17 | grouped aggregate | 400.55 | **7.82** | 16.07 | 18.40 | 57 MiB |
| Q18 | grouped aggregate | 312.93 | **7.99** | 18.04 | 17.96 | 58 MiB |
| Q19 | grouped aggregate | 506.22 | **18.46** | 33.46 | 65.41 | 117 MiB |
| Q20 | filter | 163.33 | 0.52 | 2.18 | **0.16** | 32 MiB |
| Q21 | filter | 214.87 | 42.77 | 104.59 | **18.92** | 61 MiB |
| Q22 | grouped aggregate | 212.80 | 35.70 | 47.66 | **20.08** | 62 MiB |
| Q23 | grouped aggregate | 180.54 | 99.67 | 165.56 | **36.03** | 88 MiB |
| Q24 | filter | 212.78 | 52.03 | 168.58 | **31.03** | 129 MiB |
| Q25 | filter | 214.50 | **2.28** | 8.79 | 4.77 | 36 MiB |
| Q26 | filter | 208.18 | **1.76** | 5.57 | 3.95 | 33 MiB |
| Q27 | filter | 212.35 | **2.21** | 9.54 | 5.07 | 35 MiB |
| Q30 | full scan | 1,465.92 | 6.06 | 8.95 | **1.58** | 33 MiB |
| Q31 | grouped aggregate | 229.39 | **4.65** | 12.20 | 7.17 | 41 MiB |
| Q32 | grouped aggregate | 239.20 | **5.60** | 16.54 | 11.48 | 62 MiB |
| Q33 | grouped aggregate | 647.31 | **30.76** | 51.46 | 173.60 | 267 MiB |
| Q34 | grouped aggregate | 672.32 | **26.93** | 78.93 | 108.15 | 273 MiB |
| Q35 | grouped aggregate | 855.35 | **30.01** | 77.88 | 106.62 | 277 MiB |
| Q36 | grouped aggregate | 447.77 | **5.33** | 10.09 | 26.17 | 59 MiB |
| Q37 | grouped aggregate | 421.86 | **16.18** | 61.50 | 55.61 | 154 MiB |
| Q38 | grouped aggregate | 334.19 | **4.67** | 43.47 | 8.71 | 51 MiB |
| Q39 | grouped aggregate | 207.03 | 8.60 | 32.70 | **5.16** | 61 MiB |
| Q40 | grouped aggregate | 776.94 | **39.31** | 147.96 | 144.10 | 285 MiB |
| Q41 | grouped aggregate | 233.79 | **3.45** | 12.64 | 3.64 | 47 MiB |
| Q42 | grouped aggregate | 246.73 | **2.86** | 11.75 | 3.75 | 42 MiB |
| Q43 | time bucket | 269.98 | **3.05** | 10.00 | 6.81 | 37 MiB |

SquishDB cannot run these queries, so no engine was timed on them:

| Query | Missing in SquishDB | Error |
|---|---|---|
| Q28 | no STRLEN function | `SQL error: Expected RParen, got LParen` |
| Q29 | no REGEXP_REPLACE function and no STRLEN function | `SQL error: Expected keyword 'FROM', got LParen` |

## tpch

TPC-H tables from the dbgen of DuckDB's tpch extension. Generated data. All eight tables at scale factor 0.1, with the fixed dbgen seed. No keys and no indexes.

Derived from TPC-H and not comparable to published TPC-H results. It runs 11 of the 22 queries, with fixed parameters, no refresh functions and no throughput test.

```bash
python3 benchmarks/real_world.py --preset tpch
```

- Code: [923fb1f0f57635b3d9a876e94d2edfa668d08063](https://github.com/F1nnD3v/squishdb/tree/923fb1f0f57635b3d9a876e94d2edfa668d08063). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: INTEL(R) XEON(R) PLATINUM 8573C, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-26T18:46:30+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 2.29 s | 232 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.75 s | 239 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.20 s | n/a |
| SquishDB | 22,170,356 |  | 1.59 s | 103 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 425.40 | **6.54** | 15.18 | 13.75 | 47 MiB |
| Q3 | join | 205.53 | **10.75** | 17.84 | 18.29 | 56 MiB |
| Q5 | join | 7,814.67 | **9.93** | 20.96 | 30.38 | 65 MiB |
| Q6 | filter | 39.59 | **2.25** | 7.38 | 4.03 | 41 MiB |
| Q10 | join | 85.86 | **10.72** | 22.05 | 35.03 | 61 MiB |
| Q12 | join | 97.90 | **5.01** | 12.35 | 25.75 | 48 MiB |
| Q13 | join | 342.80 | **22.92** | 34.09 | 71.26 | 125 MiB |
| Q14 | join | 45.57 | **4.04** | 10.28 | 14.15 | 55 MiB |
| Q16 | join | 33.80 | **6.94** | 8.70 | 10.96 | 36 MiB |
| Q18 | join | 330.85 | **9.60** | 19.18 | 33.40 | 62 MiB |
| Q19 | join | 65.23 | **4.86** | 10.99 | 19.16 | 56 MiB |

SquishDB cannot run these queries, so no engine was timed on them:

| Query | Missing in SquishDB | Error |
|---|---|---|
| Q2 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q4 | no EXISTS | `SQL error: Expected ';' or end of input after statement, got LParen` |
| Q7 | no EXTRACT or other date functions | `SQL error: Expected keyword 'FROM', got LParen` |
| Q8 | no EXTRACT or other date functions | `SQL error: Expected keyword 'FROM', got LParen` |
| Q9 | no EXTRACT or other date functions | `SQL error: Expected keyword 'FROM', got LParen` |
| Q11 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q15 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q17 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q20 | no scalar subqueries | `SQL error: Expected RParen, got Ident("MAX")` |
| Q21 | no EXISTS | `SQL error: Expected ';' or end of input after statement, got LParen` |
| Q22 | no scalar subqueries and no EXISTS | `SQL error: Expected RParen, got Ident("MAX")` |
