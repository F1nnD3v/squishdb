# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [37627c01fd63a355b9a1889d034dcb5d2c9997d5](https://github.com/F1nnD3v/squishdb/tree/37627c01fd63a355b9a1889d034dcb5d2c9997d5). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-27T20:49:13+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-27, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.68 s | 165 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.33 s | 154 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.16 s | n/a |
| SquishDB | 4,614,295 |  | 0.72 s | 67 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 40.07 | **1.26** | 4.63 | 2.42 | 31 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 34.17 | 1.37 | 3.81 | **0.74** | 30 MiB |
| the same time range, BETWEEN | filter | 32.34 | 1.36 | 3.82 | **0.74** | 30 MiB |
| GROUP BY carrier | grouped aggregate | 135.07 | **2.18** | 6.08 | 2.42 | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 232.22 | **3.98** | 8.64 | 6.02 | 35 MiB |
| 86400 s time buckets | time bucket | 132.54 | **4.74** | 9.98 | 5.33 | 31 MiB |
| text equality on dest | filter | 27.64 | **1.47** | 4.19 | 2.25 | 31 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [37627c01fd63a355b9a1889d034dcb5d2c9997d5](https://github.com/F1nnD3v/squishdb/tree/37627c01fd63a355b9a1889d034dcb5d2c9997d5). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: AMD EPYC 7763 64-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-27T20:49:19+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-27, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 7.16 s | 207 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 0.94 s | 570 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.54 s | n/a |
| SquishDB | 33,767,085 |  | 4.59 s | 87 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 346.23 | **5.37** | 15.20 | 5.44 | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 321.88 | 2.07 | 27.89 | **1.20** | 32 MiB |
| the same time range, BETWEEN | filter | 308.55 | 2.05 | 28.40 | **1.20** | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 1,095.33 | **7.33** | 25.88 | 13.98 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 1,345.64 | **11.81** | 23.55 | 14.38 | 37 MiB |
| 3600 s time buckets | time bucket | 1,410.86 | 19.84 | 55.52 | **10.97** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 215.89 | **5.24** | 10.40 | 8.42 | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [37627c01fd63a355b9a1889d034dcb5d2c9997d5](https://github.com/F1nnD3v/squishdb/tree/37627c01fd63a355b9a1889d034dcb5d2c9997d5). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-27T20:49:09+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-27, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.73 s | 193 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.30 s | 133 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.29 s | n/a |
| SquishDB | 5,038,505 |  | 0.50 s | 61 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 95.75 | **4.17** | 10.84 | 5.17 | 38 MiB |
| sum of pushed commits | filter | 28.04 | **2.00** | 4.80 | 2.36 | 31 MiB |
| repository name search | filter | 32.91 | 9.04 | 35.07 | **6.01** | 40 MiB |
| events by type | grouped aggregate | 175.63 | **10.89** | 22.96 | 11.14 | 45 MiB |
| pull request and issue actions | grouped aggregate | 30.18 | 2.25 | 4.84 | **1.80** | 30 MiB |
| top repositories by events | grouped aggregate | 139.63 | **13.32** | 33.03 | 16.30 | 60 MiB |
| top repositories by stars | grouped aggregate | 21.07 | 6.11 | 13.78 | **2.48** | 42 MiB |
| events per minute | time bucket | 85.23 | 2.20 | 4.34 | **1.87** | 31 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [37627c01fd63a355b9a1889d034dcb5d2c9997d5](https://github.com/F1nnD3v/squishdb/tree/37627c01fd63a355b9a1889d034dcb5d2c9997d5). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-27T20:49:04+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-27, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-27, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 17.51 s | 451 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 3.33 s | 1,374 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 4.35 s | n/a |
| SquishDB | 63,156,827 |  | 12.82 s | 309 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 178.15 | 0.40 | 1.51 | **0.01** | 32 MiB |
| Q2 | filter | 284.64 | 0.67 | 3.10 | **0.60** | 33 MiB |
| Q3 | full scan | 317.47 | 1.31 | 6.17 | **0.96** | 33 MiB |
| Q4 | full scan | 237.07 | **1.44** | 5.08 | 1.64 | 33 MiB |
| Q5 | full scan | 306.46 | **4.72** | 9.85 | 4.79 | 42 MiB |
| Q6 | full scan | 506.95 | **2.66** | 8.59 | 4.57 | 40 MiB |
| Q7 | full scan | 252.09 | **0.47** | 1.62 | 0.49 | 32 MiB |
| Q8 | grouped aggregate | 285.80 | 1.05 | 3.51 | **0.64** | 33 MiB |
| Q9 | grouped aggregate | 467.35 | **6.28** | 13.48 | 6.91 | 44 MiB |
| Q10 | grouped aggregate | 628.97 | 11.50 | 22.70 | **9.79** | 46 MiB |
| Q11 | grouped aggregate | 285.44 | 2.70 | 6.77 | **2.34** | 35 MiB |
| Q12 | grouped aggregate | 288.17 | 3.06 | 7.69 | **2.48** | 36 MiB |
| Q13 | grouped aggregate | 321.82 | **3.80** | 9.61 | 5.02 | 38 MiB |
| Q14 | grouped aggregate | 325.73 | **5.43** | 12.39 | 7.87 | 44 MiB |
| Q15 | grouped aggregate | 336.41 | **4.48** | 11.21 | 5.02 | 40 MiB |
| Q16 | grouped aggregate | 382.73 | 5.72 | 11.10 | **4.98** | 43 MiB |
| Q17 | grouped aggregate | 564.65 | **10.04** | 18.35 | 11.90 | 51 MiB |
| Q18 | grouped aggregate | 425.87 | **10.17** | 18.68 | 12.11 | 50 MiB |
| Q19 | grouped aggregate | 700.65 | **23.12** | 38.62 | 42.10 | 89 MiB |
| Q20 | filter | 226.09 | 0.47 | 2.41 | **0.17** | 32 MiB |
| Q21 | filter | 283.42 | 55.31 | 127.55 | **20.48** | 60 MiB |
| Q22 | grouped aggregate | 284.19 | 45.46 | 54.89 | **21.66** | 63 MiB |
| Q23 | grouped aggregate | 256.15 | 122.67 | 210.25 | **42.59** | 88 MiB |
| Q24 | filter | 286.38 | 65.78 | 200.07 | **31.32** | 130 MiB |
| Q25 | filter | 294.02 | **2.68** | 10.60 | 4.63 | 36 MiB |
| Q26 | filter | 295.92 | **2.31** | 7.37 | 3.24 | 34 MiB |
| Q27 | filter | 292.79 | **2.62** | 9.88 | 4.35 | 36 MiB |
| Q30 | full scan | 2,306.19 | 7.70 | 10.71 | **2.13** | 34 MiB |
| Q31 | grouped aggregate | 324.09 | **4.87** | 14.21 | 6.05 | 40 MiB |
| Q32 | grouped aggregate | 326.73 | **6.48** | 17.86 | 9.65 | 59 MiB |
| Q33 | grouped aggregate | 840.04 | **38.15** | 66.03 | 84.74 | 211 MiB |
| Q34 | grouped aggregate | 829.46 | **31.07** | 88.84 | 57.19 | 182 MiB |
| Q35 | grouped aggregate | 1,101.56 | **36.12** | 88.48 | 57.39 | 191 MiB |
| Q36 | grouped aggregate | 593.35 | 6.06 | 11.53 | **4.97** | 41 MiB |
| Q37 | grouped aggregate | 534.98 | **19.78** | 72.53 | 30.32 | 112 MiB |
| Q38 | grouped aggregate | 428.95 | **5.19** | 53.99 | 7.73 | 47 MiB |
| Q39 | grouped aggregate | 289.96 | 10.17 | 37.54 | **6.68** | 62 MiB |
| Q40 | grouped aggregate | 995.17 | **45.36** | 176.06 | 80.97 | 167 MiB |
| Q41 | grouped aggregate | 322.91 | **3.40** | 15.32 | 3.45 | 46 MiB |
| Q42 | grouped aggregate | 332.63 | **3.03** | 13.12 | 4.46 | 42 MiB |
| Q43 | time bucket | 365.01 | **3.51** | 12.08 | 8.06 | 38 MiB |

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

- Code: [37627c01fd63a355b9a1889d034dcb5d2c9997d5](https://github.com/F1nnD3v/squishdb/tree/37627c01fd63a355b9a1889d034dcb5d2c9997d5). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-27T20:49:08+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 2.57 s | 232 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.76 s | 238 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.29 s | n/a |
| SquishDB | 22,170,356 |  | 1.88 s | 103 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 530.56 | **7.24** | 17.01 | 15.23 | 47 MiB |
| Q3 | join | 249.98 | 11.42 | 16.82 | **7.93** | 59 MiB |
| Q5 | join | 10,107.60 | **10.37** | 20.48 | 14.69 | 74 MiB |
| Q6 | filter | 57.24 | **2.31** | 8.02 | 3.72 | 42 MiB |
| Q10 | join | 112.85 | **10.93** | 25.23 | 14.43 | 61 MiB |
| Q12 | join | 120.33 | **5.22** | 13.58 | 11.12 | 49 MiB |
| Q13 | join | 487.26 | 20.11 | 34.87 | **14.45** | 52 MiB |
| Q14 | join | 62.53 | **3.74** | 10.99 | 4.15 | 49 MiB |
| Q16 | join | 39.38 | 7.08 | 9.05 | **5.48** | 35 MiB |
| Q18 | join | 376.93 | **9.89** | 21.42 | 17.97 | 60 MiB |
| Q19 | join | 85.25 | **4.73** | 11.97 | 6.37 | 53 MiB |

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
