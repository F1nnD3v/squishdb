# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [fae3ed632a41a0e090a83a504490099e13c2c36d](https://github.com/F1nnD3v/squishdb/tree/fae3ed632a41a0e090a83a504490099e13c2c36d). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T18:10:26+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-30, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.76 s | 163 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.31 s | 149 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.13 s | n/a |
| SquishDB | 4,614,295 |  | 0.56 s | 116 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 34.52 | **1.01** | 3.88 | 1.59 | 31 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 29.15 | 1.11 | 3.10 | **0.45** | 30 MiB |
| the same time range, BETWEEN | filter | 27.72 | 1.09 | 3.11 | **0.45** | 30 MiB |
| GROUP BY carrier | grouped aggregate | 106.68 | **1.57** | 4.65 | 1.60 | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 185.16 | **2.90** | 6.61 | 4.57 | 34 MiB |
| 86400 s time buckets | time bucket | 106.66 | 3.64 | 8.17 | **3.51** | 31 MiB |
| text equality on dest | filter | 24.54 | 1.16 | 3.29 | **1.07** | 31 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [fae3ed632a41a0e090a83a504490099e13c2c36d](https://github.com/F1nnD3v/squishdb/tree/fae3ed632a41a0e090a83a504490099e13c2c36d). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T18:10:25+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-30, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 8.66 s | 208 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 1.04 s | 559 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.06 s | n/a |
| SquishDB | 33,767,085 |  | 2.45 s | 91 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 296.12 | **4.48** | 11.75 | 4.51 | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 271.50 | 1.66 | 21.98 | **0.98** | 32 MiB |
| the same time range, BETWEEN | filter | 257.92 | 1.64 | 21.86 | **0.97** | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 863.72 | **5.80** | 20.42 | 6.99 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 1,066.90 | 9.01 | 18.21 | **6.18** | 37 MiB |
| 3600 s time buckets | time bucket | 1,119.81 | 15.64 | 43.57 | **8.51** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 189.55 | 3.96 | 7.79 | **2.51** | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [fae3ed632a41a0e090a83a504490099e13c2c36d](https://github.com/F1nnD3v/squishdb/tree/fae3ed632a41a0e090a83a504490099e13c2c36d). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: INTEL(R) XEON(R) PLATINUM 8573C, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T18:10:53+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-30, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.74 s | 186 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.32 s | 133 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.30 s | n/a |
| SquishDB | 5,038,505 |  | 0.37 s | 72 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 93.83 | **4.67** | 11.15 | 5.15 | 38 MiB |
| sum of pushed commits | filter | 25.03 | 2.30 | 5.19 | **1.68** | 31 MiB |
| repository name search | filter | 33.15 | 11.78 | 39.96 | **6.92** | 40 MiB |
| events by type | grouped aggregate | 184.05 | 12.10 | 24.74 | **10.85** | 46 MiB |
| pull request and issue actions | grouped aggregate | 28.40 | 2.53 | 5.19 | **1.11** | 30 MiB |
| top repositories by events | grouped aggregate | 144.90 | **14.83** | 37.45 | 16.17 | 60 MiB |
| top repositories by stars | grouped aggregate | 19.01 | 6.82 | 15.97 | **2.40** | 42 MiB |
| events per minute | time bucket | 88.07 | 2.63 | 4.83 | **2.15** | 31 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [fae3ed632a41a0e090a83a504490099e13c2c36d](https://github.com/F1nnD3v/squishdb/tree/fae3ed632a41a0e090a83a504490099e13c2c36d). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T18:10:49+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-30, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-30, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 11.05 s | 446 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 3.21 s | 1,384 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 5.38 s | n/a |
| SquishDB | 63,156,827 |  | 8.86 s | 411 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 147.08 | 0.49 | 1.96 | **0.02** | 32 MiB |
| Q2 | filter | 243.71 | 0.91 | 4.20 | **0.72** | 33 MiB |
| Q3 | full scan | 274.41 | 1.82 | 5.93 | **1.58** | 33 MiB |
| Q4 | full scan | 211.73 | **1.95** | 6.02 | 2.29 | 33 MiB |
| Q5 | full scan | 282.39 | 5.26 | 10.79 | **4.73** | 43 MiB |
| Q6 | full scan | 486.96 | **3.31** | 9.78 | 4.03 | 39 MiB |
| Q7 | full scan | 221.57 | **0.58** | 2.06 | 0.96 | 32 MiB |
| Q8 | grouped aggregate | 244.06 | 1.30 | 4.07 | **0.75** | 33 MiB |
| Q9 | grouped aggregate | 476.27 | 8.02 | 16.35 | **7.31** | 45 MiB |
| Q10 | grouped aggregate | 628.77 | 14.35 | 25.71 | **10.59** | 47 MiB |
| Q11 | grouped aggregate | 252.42 | 3.41 | 7.91 | **2.74** | 34 MiB |
| Q12 | grouped aggregate | 248.33 | 3.78 | 8.59 | **2.95** | 35 MiB |
| Q13 | grouped aggregate | 285.71 | 4.50 | 10.72 | **4.24** | 37 MiB |
| Q14 | grouped aggregate | 295.74 | **6.69** | 14.45 | 7.82 | 44 MiB |
| Q15 | grouped aggregate | 303.36 | 5.45 | 15.00 | **4.89** | 39 MiB |
| Q16 | grouped aggregate | 378.97 | 6.90 | 15.94 | **5.68** | 44 MiB |
| Q17 | grouped aggregate | 562.38 | 12.47 | 26.11 | **12.07** | 51 MiB |
| Q18 | grouped aggregate | 406.95 | **12.13** | 20.76 | 12.65 | 51 MiB |
| Q19 | grouped aggregate | 706.43 | **30.75** | 48.71 | 36.34 | 90 MiB |
| Q20 | filter | 193.32 | 0.64 | 3.35 | **0.30** | 32 MiB |
| Q21 | filter | 266.77 | 69.76 | 146.59 | **25.79** | 63 MiB |
| Q22 | grouped aggregate | 267.60 | 57.24 | 65.06 | **26.99** | 64 MiB |
| Q23 | grouped aggregate | 237.85 | 157.71 | 244.10 | **42.97** | 88 MiB |
| Q24 | filter | 267.93 | 82.75 | 235.60 | **47.59** | 129 MiB |
| Q25 | filter | 255.78 | **3.52** | 11.58 | 4.91 | 35 MiB |
| Q26 | filter | 256.70 | **2.90** | 9.03 | 3.76 | 33 MiB |
| Q27 | filter | 253.36 | **3.40** | 11.92 | 5.14 | 36 MiB |
| Q30 | full scan | 2,024.38 | 9.44 | 12.58 | **2.57** | 34 MiB |
| Q31 | grouped aggregate | 290.35 | 6.33 | 16.48 | **5.93** | 40 MiB |
| Q32 | grouped aggregate | 293.08 | **8.35** | 22.41 | 9.26 | 58 MiB |
| Q33 | grouped aggregate | 893.28 | **53.23** | 83.58 | 71.85 | 208 MiB |
| Q34 | grouped aggregate | 834.05 | **40.52** | 104.86 | 57.22 | 151 MiB |
| Q35 | grouped aggregate | 1,122.70 | **46.55** | 108.58 | 54.29 | 171 MiB |
| Q36 | grouped aggregate | 614.57 | 7.39 | 13.26 | **5.27** | 41 MiB |
| Q37 | grouped aggregate | 519.21 | **24.82** | 90.16 | 28.71 | 113 MiB |
| Q38 | grouped aggregate | 411.96 | **6.83** | 62.86 | 8.86 | 46 MiB |
| Q39 | grouped aggregate | 255.35 | 13.19 | 46.99 | **8.16** | 63 MiB |
| Q40 | grouped aggregate | 979.74 | **60.86** | 211.32 | 75.26 | 167 MiB |
| Q41 | grouped aggregate | 286.45 | 4.27 | 19.03 | **3.34** | 45 MiB |
| Q42 | grouped aggregate | 295.59 | **4.15** | 16.17 | 5.77 | 42 MiB |
| Q43 | time bucket | 345.27 | **4.71** | 14.57 | 4.74 | 39 MiB |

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

- Code: [fae3ed632a41a0e090a83a504490099e13c2c36d](https://github.com/F1nnD3v/squishdb/tree/fae3ed632a41a0e090a83a504490099e13c2c36d). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T18:10:46+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 1.93 s | 238 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.71 s | 239 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.51 s | n/a |
| SquishDB | 22,170,356 |  | 1.66 s | 110 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 609.79 | **8.97** | 20.21 | 9.53 | 47 MiB |
| Q3 | join | 289.30 | 13.17 | 25.74 | **7.08** | 57 MiB |
| Q5 | join | 11,198.30 | 13.64 | 22.48 | **9.82** | 69 MiB |
| Q6 | filter | 59.56 | **2.58** | 8.78 | 3.41 | 41 MiB |
| Q10 | join | 120.23 | **10.80** | 28.81 | 12.55 | 60 MiB |
| Q12 | join | 133.98 | **6.06** | 15.93 | 6.75 | 46 MiB |
| Q13 | join | 499.59 | 24.49 | 40.18 | **18.29** | 53 MiB |
| Q14 | join | 66.45 | 4.41 | 12.33 | **3.80** | 48 MiB |
| Q16 | join | 46.48 | 8.42 | 10.43 | **6.00** | 34 MiB |
| Q18 | join | 450.40 | 12.20 | 25.74 | **12.04** | 51 MiB |
| Q19 | join | 93.34 | 5.58 | 14.19 | **5.24** | 51 MiB |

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
