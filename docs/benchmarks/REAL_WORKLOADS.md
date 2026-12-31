# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [03d243e45e9e58539484f4f5cf32cab87db57ef3](https://github.com/F1nnD3v/squishdb/tree/03d243e45e9e58539484f4f5cf32cab87db57ef3). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-31T20:43:11+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-31, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.61 s | 165 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.24 s | 149 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.10 s | n/a |
| SquishDB | 4,614,295 |  | 0.16 s | 57 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 22.51 | **0.75** | 2.80 | 1.05 | 31 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 19.23 | 0.87 | 2.48 | **0.33** | 31 MiB |
| the same time range, BETWEEN | filter | 18.35 | 0.86 | 2.46 | **0.33** | 31 MiB |
| GROUP BY carrier | grouped aggregate | 80.14 | 1.17 | 3.42 | **1.13** | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 139.80 | **2.06** | 4.79 | 3.31 | 34 MiB |
| 86400 s time buckets | time bucket | 72.69 | 2.66 | 6.22 | **2.42** | 31 MiB |
| text equality on dest | filter | 16.07 | 0.83 | 2.58 | **0.73** | 31 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [03d243e45e9e58539484f4f5cf32cab87db57ef3](https://github.com/F1nnD3v/squishdb/tree/03d243e45e9e58539484f4f5cf32cab87db57ef3). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-31T20:43:39+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-31, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 7.04 s | 208 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 0.93 s | 531 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.54 s | n/a |
| SquishDB | 33,767,085 |  | 1.23 s | 65 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 345.36 | **5.14** | 14.53 | 5.41 | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 322.23 | 2.02 | 26.92 | **1.12** | 32 MiB |
| the same time range, BETWEEN | filter | 312.15 | 2.05 | 27.49 | **1.12** | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 1,089.84 | **7.17** | 24.96 | 8.34 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 1,322.24 | 11.26 | 22.62 | **7.71** | 37 MiB |
| 3600 s time buckets | time bucket | 1,406.89 | 18.98 | 53.36 | **10.63** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 213.95 | 4.98 | 9.82 | **3.00** | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [03d243e45e9e58539484f4f5cf32cab87db57ef3](https://github.com/F1nnD3v/squishdb/tree/03d243e45e9e58539484f4f5cf32cab87db57ef3). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: INTEL(R) XEON(R) PLATINUM 8573C, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-31T20:43:56+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-31, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.74 s | 192 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.32 s | 137 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.30 s | n/a |
| SquishDB | 5,038,505 |  | 0.24 s | 43 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 93.05 | **4.62** | 10.82 | 4.97 | 38 MiB |
| sum of pushed commits | filter | 24.35 | 2.26 | 5.15 | **1.65** | 31 MiB |
| repository name search | filter | 32.96 | 11.74 | 39.99 | **6.94** | 41 MiB |
| events by type | grouped aggregate | 182.69 | 12.10 | 24.64 | **10.88** | 45 MiB |
| pull request and issue actions | grouped aggregate | 28.17 | 2.59 | 5.20 | **1.07** | 30 MiB |
| top repositories by events | grouped aggregate | 142.73 | **15.08** | 36.93 | 16.05 | 60 MiB |
| top repositories by stars | grouped aggregate | 18.55 | 6.79 | 15.65 | **2.35** | 41 MiB |
| events per minute | time bucket | 86.99 | 2.52 | 4.79 | **2.08** | 31 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [03d243e45e9e58539484f4f5cf32cab87db57ef3](https://github.com/F1nnD3v/squishdb/tree/03d243e45e9e58539484f4f5cf32cab87db57ef3). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-31T20:43:40+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-31, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-31, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.30x smaller | 14.15 s | 450 MiB |
| DuckDB | 153,890,816 | 2.46x smaller | 3.16 s | 1,362 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.18x smaller | 5.39 s | n/a |
| SquishDB | 62,661,183 |  | 3.47 s | 92 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 166.89 | 0.44 | 1.91 | **0.02** | 32 MiB |
| Q2 | filter | 297.17 | 0.84 | 3.51 | **0.61** | 32 MiB |
| Q3 | full scan | 334.82 | 1.48 | 5.95 | **1.19** | 33 MiB |
| Q4 | full scan | 243.97 | **1.72** | 6.46 | 1.85 | 33 MiB |
| Q5 | full scan | 330.75 | 5.59 | 11.34 | **4.61** | 43 MiB |
| Q6 | full scan | 573.08 | **3.77** | 10.98 | 4.12 | 39 MiB |
| Q7 | full scan | 260.91 | 0.58 | 2.04 | **0.53** | 32 MiB |
| Q8 | grouped aggregate | 298.28 | 1.31 | 3.98 | **0.65** | 33 MiB |
| Q9 | grouped aggregate | 546.34 | 7.75 | 16.14 | **7.61** | 44 MiB |
| Q10 | grouped aggregate | 743.88 | 13.85 | 32.47 | **10.54** | 45 MiB |
| Q11 | grouped aggregate | 305.83 | 3.41 | 7.49 | **2.44** | 34 MiB |
| Q12 | grouped aggregate | 304.32 | 3.86 | 8.57 | **2.67** | 35 MiB |
| Q13 | grouped aggregate | 346.48 | 4.42 | 11.32 | **3.87** | 37 MiB |
| Q14 | grouped aggregate | 356.17 | **6.30** | 14.77 | 7.80 | 43 MiB |
| Q15 | grouped aggregate | 361.80 | 5.33 | 13.02 | **4.48** | 38 MiB |
| Q16 | grouped aggregate | 441.55 | 6.74 | 13.05 | **5.12** | 42 MiB |
| Q17 | grouped aggregate | 663.12 | 12.37 | 21.89 | **10.98** | 51 MiB |
| Q18 | grouped aggregate | 487.67 | 12.07 | 22.47 | **11.57** | 50 MiB |
| Q19 | grouped aggregate | 823.47 | **30.20** | 50.36 | 36.99 | 92 MiB |
| Q20 | filter | 232.37 | 0.61 | 3.17 | **0.25** | 32 MiB |
| Q21 | filter | 309.02 | 74.37 | 161.61 | **26.69** | 62 MiB |
| Q22 | grouped aggregate | 312.33 | 60.90 | 69.10 | **28.18** | 63 MiB |
| Q23 | grouped aggregate | 274.11 | 163.31 | 265.09 | **41.30** | 88 MiB |
| Q24 | filter | 312.89 | 87.76 | 244.98 | **46.68** | 134 MiB |
| Q25 | filter | 311.61 | **3.39** | 14.68 | 4.82 | 36 MiB |
| Q26 | filter | 317.63 | **2.92** | 8.24 | 3.65 | 33 MiB |
| Q27 | filter | 317.83 | **3.36** | 11.99 | 4.81 | 35 MiB |
| Q30 | full scan | 2,663.18 | 9.68 | 13.13 | **2.56** | 34 MiB |
| Q31 | grouped aggregate | 351.78 | 6.21 | 17.13 | **5.52** | 40 MiB |
| Q32 | grouped aggregate | 354.34 | **8.31** | 21.71 | 8.46 | 58 MiB |
| Q33 | grouped aggregate | 995.85 | **46.57** | 89.91 | 73.90 | 194 MiB |
| Q34 | grouped aggregate | 958.00 | **39.06** | 110.78 | 55.00 | 168 MiB |
| Q35 | grouped aggregate | 1,288.88 | **44.27** | 112.68 | 46.35 | 177 MiB |
| Q36 | grouped aggregate | 714.45 | 7.55 | 14.05 | **5.03** | 41 MiB |
| Q37 | grouped aggregate | 608.02 | **23.71** | 86.45 | 27.34 | 116 MiB |
| Q38 | grouped aggregate | 487.47 | **6.62** | 66.42 | 8.29 | 47 MiB |
| Q39 | grouped aggregate | 306.29 | 13.19 | 46.27 | **7.59** | 63 MiB |
| Q40 | grouped aggregate | 1,156.10 | **54.71** | 206.91 | 68.23 | 169 MiB |
| Q41 | grouped aggregate | 356.47 | 4.12 | 18.15 | **3.05** | 46 MiB |
| Q42 | grouped aggregate | 380.56 | **3.93** | 15.77 | 5.42 | 43 MiB |
| Q43 | time bucket | 405.84 | 4.65 | 14.31 | **4.16** | 39 MiB |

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

- Code: [03d243e45e9e58539484f4f5cf32cab87db57ef3](https://github.com/F1nnD3v/squishdb/tree/03d243e45e9e58539484f4f5cf32cab87db57ef3). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: Intel(R) Xeon(R) 6975P-C, 4 logical cores, Linux-7.0.0-1021-aws-x86_64-with-glibc2.43, 2026-12-31T20:43:50+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 1.18 s | 225 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.56 s | 236 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.11 s | n/a |
| SquishDB | 22,170,356 |  | 0.70 s | 93 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 374.09 | **5.60** | 13.45 | 8.16 | 47 MiB |
| Q3 | join | 186.36 | **5.38** | 14.88 | 5.60 | 56 MiB |
| Q5 | join | 6,709.88 | **8.25** | 18.34 | 8.82 | 67 MiB |
| Q6 | filter | 39.50 | **2.03** | 6.31 | 2.64 | 41 MiB |
| Q10 | join | 80.21 | **8.61** | 20.30 | 9.78 | 59 MiB |
| Q12 | join | 92.86 | **4.52** | 11.08 | 5.57 | 46 MiB |
| Q13 | join | 306.93 | 20.94 | 30.35 | **14.76** | 53 MiB |
| Q14 | join | 43.74 | 3.65 | 9.02 | **3.13** | 49 MiB |
| Q16 | join | 31.34 | 6.00 | 7.96 | **4.65** | 35 MiB |
| Q18 | join | 299.56 | **8.54** | 18.19 | 9.21 | 50 MiB |
| Q19 | join | 65.65 | **4.16** | 9.76 | 4.21 | 51 MiB |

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
