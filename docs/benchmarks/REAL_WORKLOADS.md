# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [ba7e928d9bd881f3d800ef352f8657d91a6ba6cd](https://github.com/F1nnD3v/squishdb/tree/ba7e928d9bd881f3d800ef352f8657d91a6ba6cd). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T23:44:11+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-25, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.75 s | 163 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.31 s | 154 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.13 s | n/a |
| SquishDB | 4,614,295 |  | 0.59 s | 66 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 33.98 | **1.00** | 3.69 | 5.04 | 30 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 28.52 | **1.10** | 3.02 | 2.09 | 29 MiB |
| the same time range, BETWEEN | filter | 26.96 | **1.09** | 3.01 | 2.09 | 29 MiB |
| GROUP BY carrier | grouped aggregate | 105.72 | **1.56** | 4.43 | 3.61 | 30 MiB |
| GROUP BY tailnum | grouped aggregate | 182.07 | **2.87** | 6.31 | 28.97 | 32 MiB |
| 86400 s time buckets | time bucket | 106.43 | **3.68** | 8.14 | 9.22 | 29 MiB |
| text equality on dest | filter | 24.18 | **1.16** | 3.31 | 4.31 | 29 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [ba7e928d9bd881f3d800ef352f8657d91a6ba6cd](https://github.com/F1nnD3v/squishdb/tree/ba7e928d9bd881f3d800ef352f8657d91a6ba6cd). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T23:44:30+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-25, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 7.04 s | 208 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 0.94 s | 532 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.57 s | n/a |
| SquishDB | 33,767,085 |  | 4.47 s | 86 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 342.46 | **5.28** | 14.83 | 40.81 | 30 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 321.34 | **2.05** | 27.76 | 10.90 | 30 MiB |
| the same time range, BETWEEN | filter | 305.65 | **2.07** | 28.19 | 10.89 | 30 MiB |
| GROUP BY payment_type | grouped aggregate | 1,091.10 | **7.28** | 25.54 | 31.42 | 30 MiB |
| GROUP BY PULocationID | grouped aggregate | 1,337.42 | **11.59** | 23.31 | 48.51 | 30 MiB |
| 3600 s time buckets | time bucket | 1,408.94 | **19.47** | 55.06 | 51.84 | 30 MiB |
| text equality on store_and_fwd_flag | filter | 212.46 | **4.98** | 9.99 | 30.29 | 29 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [ba7e928d9bd881f3d800ef352f8657d91a6ba6cd](https://github.com/F1nnD3v/squishdb/tree/ba7e928d9bd881f3d800ef352f8657d91a6ba6cd). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T23:44:28+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-25, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.53 s | 187 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.27 s | 137 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.31 s | n/a |
| SquishDB | 5,038,505 |  | 0.47 s | 60 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 87.06 | **4.34** | 10.29 | 10.79 | 34 MiB |
| sum of pushed commits | filter | 23.95 | **2.14** | 4.71 | 4.00 | 29 MiB |
| repository name search | filter | 31.78 | **11.31** | 37.23 | 26.39 | 33 MiB |
| events by type | grouped aggregate | 180.72 | **11.84** | 23.83 | 19.25 | 39 MiB |
| pull request and issue actions | grouped aggregate | 28.93 | **2.74** | 4.87 | 3.40 | 29 MiB |
| top repositories by events | grouped aggregate | 143.20 | **15.29** | 35.43 | 50.67 | 68 MiB |
| top repositories by stars | grouped aggregate | 19.90 | **6.83** | 15.52 | 17.48 | 35 MiB |
| events per minute | time bucket | 83.11 | **2.37** | 4.39 | 3.67 | 29 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [ba7e928d9bd881f3d800ef352f8657d91a6ba6cd](https://github.com/F1nnD3v/squishdb/tree/ba7e928d9bd881f3d800ef352f8657d91a6ba6cd). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: Intel(R) Xeon(R) 6975P-C, 4 logical cores, Linux-7.0.0-1021-aws-x86_64-with-glibc2.43, 2026-12-25T23:44:24+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-25, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-25, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 12.61 s | 459 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 2.59 s | 1,372 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 4.09 s | n/a |
| SquishDB | 63,156,827 |  | 11.32 s | 309 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 127.13 | 0.38 | 1.63 | **0.02** | 32 MiB |
| Q2 | filter | 217.70 | **0.69** | 3.13 | 0.83 | 32 MiB |
| Q3 | full scan | 242.81 | **1.28** | 4.87 | 1.81 | 32 MiB |
| Q4 | full scan | 176.93 | **1.45** | 4.69 | 3.58 | 32 MiB |
| Q5 | full scan | 236.02 | **4.01** | 8.46 | 11.00 | 37 MiB |
| Q6 | full scan | 390.89 | **2.49** | 8.09 | 10.18 | 39 MiB |
| Q7 | full scan | 185.23 | **0.41** | 1.68 | 0.51 | 32 MiB |
| Q8 | grouped aggregate | 219.52 | 1.01 | 3.45 | **0.88** | 32 MiB |
| Q9 | grouped aggregate | 377.07 | **5.75** | 14.54 | 14.43 | 38 MiB |
| Q10 | grouped aggregate | 512.85 | **10.20** | 19.87 | 18.25 | 40 MiB |
| Q11 | grouped aggregate | 226.76 | **2.56** | 6.86 | 5.38 | 32 MiB |
| Q12 | grouped aggregate | 224.60 | **2.80** | 7.11 | 5.78 | 32 MiB |
| Q13 | grouped aggregate | 250.03 | **3.32** | 9.29 | 9.06 | 38 MiB |
| Q14 | grouped aggregate | 258.41 | **4.99** | 12.12 | 14.02 | 39 MiB |
| Q15 | grouped aggregate | 264.42 | **4.32** | 11.33 | 10.96 | 40 MiB |
| Q16 | grouped aggregate | 305.72 | **5.13** | 9.43 | 13.22 | 40 MiB |
| Q17 | grouped aggregate | 453.28 | **9.24** | 20.60 | 28.95 | 49 MiB |
| Q18 | grouped aggregate | 344.45 | **9.15** | 17.79 | 36.98 | 52 MiB |
| Q19 | grouped aggregate | 571.62 | **22.21** | 38.52 | 111.74 | 103 MiB |
| Q20 | filter | 169.85 | **0.56** | 2.75 | 8.84 | 273 MiB |
| Q21 | filter | 229.80 | **49.78** | 122.80 | 66.13 | 40 MiB |
| Q22 | grouped aggregate | 229.12 | **41.35** | 59.93 | 66.66 | 40 MiB |
| Q23 | grouped aggregate | 203.12 | 110.63 | 226.00 | **98.92** | 43 MiB |
| Q24 | filter | 231.21 | **60.38** | 199.83 | 107.96 | 80 MiB |
| Q25 | filter | 230.04 | **2.48** | 9.63 | 11.08 | 32 MiB |
| Q26 | filter | 229.41 | **2.03** | 6.71 | 6.59 | 32 MiB |
| Q27 | filter | 224.48 | **2.41** | 11.09 | 10.97 | 32 MiB |
| Q30 | full scan | 1,545.42 | **6.90** | 9.65 | 102.79 | 75 MiB |
| Q31 | grouped aggregate | 251.38 | **4.49** | 13.22 | 13.17 | 37 MiB |
| Q32 | grouped aggregate | 254.33 | **5.81** | 16.62 | 20.71 | 53 MiB |
| Q33 | grouped aggregate | 714.24 | **36.62** | 60.91 | 240.15 | 217 MiB |
| Q34 | grouped aggregate | 661.87 | **28.56** | 84.00 | 161.08 | 250 MiB |
| Q35 | grouped aggregate | 883.11 | **33.99** | 88.80 | 153.68 | 179 MiB |
| Q36 | grouped aggregate | 483.65 | **5.28** | 10.84 | 42.29 | 56 MiB |
| Q37 | grouped aggregate | 417.66 | **17.02** | 70.38 | 81.71 | 115 MiB |
| Q38 | grouped aggregate | 338.64 | **4.72** | 55.58 | 15.02 | 43 MiB |
| Q39 | grouped aggregate | 220.10 | **9.07** | 36.04 | 28.15 | 45 MiB |
| Q40 | grouped aggregate | 787.83 | **42.88** | 156.17 | 214.03 | 258 MiB |
| Q41 | grouped aggregate | 241.17 | **3.16** | 14.36 | 14.22 | 38 MiB |
| Q42 | grouped aggregate | 251.17 | **3.01** | 12.57 | 14.95 | 39 MiB |
| Q43 | time bucket | 285.14 | **3.20** | 11.11 | 10.20 | 35 MiB |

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

- Code: [ba7e928d9bd881f3d800ef352f8657d91a6ba6cd](https://github.com/F1nnD3v/squishdb/tree/ba7e928d9bd881f3d800ef352f8657d91a6ba6cd). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-25T23:44:27+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 1.87 s | 233 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.69 s | 235 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.45 s | n/a |
| SquishDB | 22,170,356 |  | 2.08 s | 103 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 596.31 | **8.57** | 19.42 | 65.05 | 33 MiB |
| Q3 | join | 279.48 | **12.17** | 25.02 | 128.71 | 236 MiB |
| Q5 | join | 10,881.97 | **12.98** | 25.12 | 247.29 | 441 MiB |
| Q6 | filter | 58.05 | **2.63** | 8.47 | 24.15 | 31 MiB |
| Q10 | join | 118.38 | **11.95** | 27.86 | 107.90 | 139 MiB |
| Q12 | join | 132.00 | **6.01** | 15.54 | 73.49 | 102 MiB |
| Q13 | join | 496.60 | **22.94** | 41.65 | 209.97 | 146 MiB |
| Q14 | join | 65.72 | **4.72** | 12.57 | 33.11 | 41 MiB |
| Q16 | join | 45.25 | **8.14** | 10.26 | 65.08 | 79 MiB |
| Q18 | join | 447.46 | **12.19** | 25.04 | 214.08 | 381 MiB |
| Q19 | join | 90.09 | **5.51** | 13.27 | 51.85 | 55 MiB |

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
