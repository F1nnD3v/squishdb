# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7](https://github.com/F1nnD3v/squishdb/tree/bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-29T20:56:18+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-29, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.68 s | 165 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.33 s | 154 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.16 s | n/a |
| SquishDB | 4,614,295 |  | 0.73 s | 67 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 39.75 | **1.28** | 4.62 | 2.05 | 31 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 34.53 | 1.40 | 3.85 | **0.55** | 30 MiB |
| the same time range, BETWEEN | filter | 32.87 | 1.39 | 3.79 | **0.55** | 30 MiB |
| GROUP BY carrier | grouped aggregate | 136.39 | 2.20 | 6.11 | **1.99** | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 234.16 | **4.05** | 8.78 | 5.68 | 34 MiB |
| 86400 s time buckets | time bucket | 134.23 | 4.77 | 10.08 | **4.46** | 31 MiB |
| text equality on dest | filter | 28.37 | 1.49 | 4.22 | **1.25** | 31 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7](https://github.com/F1nnD3v/squishdb/tree/bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: Intel(R) Xeon(R) 6975P-C, 4 logical cores, Linux-7.0.0-1021-aws-x86_64-with-glibc2.43, 2026-12-29T20:56:23+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-29, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 5.59 s | 207 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 0.76 s | 537 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.12 s | n/a |
| SquishDB | 33,767,085 |  | 3.36 s | 87 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 223.50 | **3.67** | 10.74 | 4.17 | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 217.80 | 1.62 | 20.59 | **1.07** | 32 MiB |
| the same time range, BETWEEN | filter | 208.22 | 1.64 | 20.85 | **1.07** | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 710.96 | **4.92** | 17.45 | 7.19 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 928.89 | 7.76 | 15.82 | **6.23** | 37 MiB |
| 3600 s time buckets | time bucket | 948.71 | 13.06 | 38.87 | **7.57** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 144.47 | 3.22 | 7.10 | **2.50** | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7](https://github.com/F1nnD3v/squishdb/tree/bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-29T20:56:05+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-29, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.63 s | 190 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.26 s | 137 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.25 s | n/a |
| SquishDB | 5,038,505 |  | 0.40 s | 61 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 80.94 | **3.51** | 8.82 | 4.39 | 38 MiB |
| sum of pushed commits | filter | 24.04 | 1.71 | 4.05 | **1.37** | 31 MiB |
| repository name search | filter | 30.54 | 8.43 | 30.82 | **5.27** | 40 MiB |
| events by type | grouped aggregate | 156.17 | **9.21** | 19.04 | 9.78 | 46 MiB |
| pull request and issue actions | grouped aggregate | 26.36 | 2.00 | 4.16 | **0.90** | 30 MiB |
| top repositories by events | grouped aggregate | 125.90 | **11.77** | 28.96 | 13.53 | 62 MiB |
| top repositories by stars | grouped aggregate | 18.95 | 5.26 | 12.18 | **1.79** | 42 MiB |
| events per minute | time bucket | 74.23 | 1.86 | 3.74 | **1.62** | 31 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7](https://github.com/F1nnD3v/squishdb/tree/bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-29T20:56:09+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-29, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-29, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 16.51 s | 444 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 3.58 s | 1,385 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 4.62 s | n/a |
| SquishDB | 63,156,827 |  | 13.36 s | 309 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 194.95 | 0.43 | 1.62 | **0.01** | 32 MiB |
| Q2 | filter | 307.07 | 0.71 | 3.32 | **0.60** | 33 MiB |
| Q3 | full scan | 347.79 | 1.30 | 6.28 | **1.15** | 33 MiB |
| Q4 | full scan | 263.31 | **1.58** | 5.12 | 1.78 | 33 MiB |
| Q5 | full scan | 327.96 | **4.59** | 9.94 | 5.04 | 43 MiB |
| Q6 | full scan | 535.59 | **2.74** | 9.13 | 4.57 | 39 MiB |
| Q7 | full scan | 262.37 | **0.48** | 1.65 | 0.60 | 32 MiB |
| Q8 | grouped aggregate | 295.59 | 1.03 | 3.38 | **0.64** | 32 MiB |
| Q9 | grouped aggregate | 480.44 | **6.33** | 12.97 | 7.18 | 44 MiB |
| Q10 | grouped aggregate | 643.23 | 11.20 | 23.58 | **9.60** | 45 MiB |
| Q11 | grouped aggregate | 294.99 | 2.71 | 6.80 | **2.24** | 34 MiB |
| Q12 | grouped aggregate | 307.79 | 3.34 | 7.81 | **2.54** | 35 MiB |
| Q13 | grouped aggregate | 341.80 | **3.89** | 9.54 | 5.04 | 38 MiB |
| Q14 | grouped aggregate | 353.84 | **5.61** | 14.62 | 8.40 | 44 MiB |
| Q15 | grouped aggregate | 365.28 | **4.71** | 11.63 | 5.33 | 40 MiB |
| Q16 | grouped aggregate | 410.61 | 5.68 | 11.85 | **4.84** | 43 MiB |
| Q17 | grouped aggregate | 613.81 | **10.53** | 20.55 | 11.07 | 50 MiB |
| Q18 | grouped aggregate | 463.57 | **10.67** | 19.91 | 11.11 | 50 MiB |
| Q19 | grouped aggregate | 747.96 | **23.95** | 40.48 | 34.29 | 88 MiB |
| Q20 | filter | 248.64 | 0.49 | 2.65 | **0.18** | 32 MiB |
| Q21 | filter | 306.12 | 58.48 | 135.47 | **22.83** | 61 MiB |
| Q22 | grouped aggregate | 303.12 | 47.12 | 55.70 | **23.20** | 63 MiB |
| Q23 | grouped aggregate | 271.81 | 134.94 | 202.21 | **40.95** | 88 MiB |
| Q24 | filter | 310.89 | 69.64 | 215.54 | **34.81** | 129 MiB |
| Q25 | filter | 320.00 | **2.91** | 10.25 | 4.32 | 35 MiB |
| Q26 | filter | 314.34 | **2.44** | 7.80 | 3.35 | 33 MiB |
| Q27 | filter | 309.18 | **2.90** | 10.74 | 4.11 | 36 MiB |
| Q30 | full scan | 2,517.37 | 7.83 | 11.34 | **2.12** | 34 MiB |
| Q31 | grouped aggregate | 355.64 | **5.18** | 15.26 | 6.46 | 40 MiB |
| Q32 | grouped aggregate | 359.13 | **6.82** | 21.06 | 8.46 | 59 MiB |
| Q33 | grouped aggregate | 914.36 | **41.15** | 69.99 | 72.65 | 207 MiB |
| Q34 | grouped aggregate | 903.50 | **34.43** | 90.11 | 57.98 | 188 MiB |
| Q35 | grouped aggregate | 1,187.23 | **38.32** | 95.97 | 61.18 | 205 MiB |
| Q36 | grouped aggregate | 665.53 | 6.31 | 12.17 | **5.00** | 41 MiB |
| Q37 | grouped aggregate | 584.47 | **22.57** | 79.55 | 29.99 | 126 MiB |
| Q38 | grouped aggregate | 471.41 | **5.42** | 58.05 | 8.01 | 45 MiB |
| Q39 | grouped aggregate | 324.09 | 11.26 | 41.79 | **7.14** | 61 MiB |
| Q40 | grouped aggregate | 1,105.32 | **50.41** | 174.66 | 66.28 | 169 MiB |
| Q41 | grouped aggregate | 362.57 | 3.58 | 16.79 | **2.74** | 45 MiB |
| Q42 | grouped aggregate | 371.04 | **3.29** | 14.08 | 4.86 | 42 MiB |
| Q43 | time bucket | 410.98 | **3.85** | 12.94 | 3.93 | 38 MiB |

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

- Code: [bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7](https://github.com/F1nnD3v/squishdb/tree/bc5a0eaf735bff14b0fdd7fbefd9f36991a9dac7). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: Intel(R) Xeon(R) Platinum 8370C CPU @ 2.80GHz, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-29T20:56:28+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 1.66 s | 239 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.76 s | 239 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.53 s | n/a |
| SquishDB | 22,170,356 |  | 2.22 s | 103 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 521.41 | **9.06** | 20.34 | 11.87 | 47 MiB |
| Q3 | join | 243.65 | 9.66 | 25.70 | **8.30** | 57 MiB |
| Q5 | join | 9,079.05 | **9.42** | 25.57 | 11.50 | 69 MiB |
| Q6 | filter | 48.38 | **3.30** | 9.48 | 3.92 | 41 MiB |
| Q10 | join | 103.00 | **12.26** | 29.63 | 14.01 | 60 MiB |
| Q12 | join | 113.31 | **6.61** | 16.42 | 8.50 | 46 MiB |
| Q13 | join | 413.15 | 25.86 | 40.02 | **18.28** | 53 MiB |
| Q14 | join | 55.75 | 5.73 | 14.82 | **4.68** | 49 MiB |
| Q16 | join | 40.65 | 8.41 | 11.43 | **6.28** | 35 MiB |
| Q18 | join | 393.90 | **12.86** | 26.51 | 20.52 | 55 MiB |
| Q19 | join | 77.49 | **5.81** | 14.29 | 6.19 | 51 MiB |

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
