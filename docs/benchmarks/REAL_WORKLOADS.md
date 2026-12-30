# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [094d444a7e262c670793816096814634dbcdce60](https://github.com/F1nnD3v/squishdb/tree/094d444a7e262c670793816096814634dbcdce60). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T15:45:15+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2026-12-30, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.69 s | 163 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.25 s | 154 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.10 s | n/a |
| SquishDB | 4,614,295 |  | 0.46 s | 153 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 23.39 | **0.77** | 2.90 | 1.12 | 31 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 19.26 | 0.89 | 2.53 | **0.33** | 31 MiB |
| the same time range, BETWEEN | filter | 18.43 | 0.86 | 2.49 | **0.33** | 31 MiB |
| GROUP BY carrier | grouped aggregate | 78.97 | 1.17 | 3.43 | **1.15** | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 138.35 | **2.10** | 4.87 | 3.34 | 35 MiB |
| 86400 s time buckets | time bucket | 75.77 | 2.78 | 6.71 | **2.59** | 31 MiB |
| text equality on dest | filter | 17.35 | 0.91 | 2.89 | **0.81** | 31 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [094d444a7e262c670793816096814634dbcdce60](https://github.com/F1nnD3v/squishdb/tree/094d444a7e262c670793816096814634dbcdce60). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: Intel(R) Xeon(R) 6973P-C, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T15:45:28+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2026-12-30, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 7.83 s | 206 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 1.06 s | 536 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.02 s | n/a |
| SquishDB | 33,767,085 |  | 3.21 s | 148 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 213.32 | **3.81** | 10.93 | 3.96 | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 210.37 | 1.70 | 20.26 | **1.03** | 32 MiB |
| the same time range, BETWEEN | filter | 200.18 | 1.64 | 20.65 | **1.08** | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 683.56 | **4.84** | 17.70 | 6.44 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 895.54 | 8.08 | 15.90 | **5.76** | 37 MiB |
| 3600 s time buckets | time bucket | 921.23 | 13.07 | 39.33 | **7.53** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 141.85 | 3.33 | 7.27 | **2.41** | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [094d444a7e262c670793816096814634dbcdce60](https://github.com/F1nnD3v/squishdb/tree/094d444a7e262c670793816096814634dbcdce60). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: Intel(R) Xeon(R) 6975P-C, 4 logical cores, Linux-7.0.0-1021-aws-x86_64-with-glibc2.43, 2026-12-30T15:45:44+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2026-12-30, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.37 s | 185 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.22 s | 133 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.24 s | n/a |
| SquishDB | 5,038,505 |  | 0.36 s | 95 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 70.47 | **3.36** | 8.35 | 3.96 | 38 MiB |
| sum of pushed commits | filter | 18.46 | 1.62 | 3.95 | **1.28** | 31 MiB |
| repository name search | filter | 24.39 | 8.59 | 30.15 | **5.05** | 41 MiB |
| events by type | grouped aggregate | 138.47 | 9.09 | 19.18 | **8.43** | 46 MiB |
| pull request and issue actions | grouped aggregate | 20.70 | 1.92 | 3.88 | **0.82** | 30 MiB |
| top repositories by events | grouped aggregate | 110.34 | **11.03** | 28.22 | 12.43 | 61 MiB |
| top repositories by stars | grouped aggregate | 14.13 | 5.01 | 12.18 | **1.74** | 42 MiB |
| events per minute | time bucket | 62.72 | 1.85 | 3.57 | **1.61** | 31 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [094d444a7e262c670793816096814634dbcdce60](https://github.com/F1nnD3v/squishdb/tree/094d444a7e262c670793816096814634dbcdce60). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T15:45:25+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2026-12-30, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2026-12-30, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.22x smaller | 16.61 s | 456 MiB |
| DuckDB | 153,890,816 | 2.44x smaller | 3.35 s | 1,372 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.17x smaller | 4.14 s | n/a |
| SquishDB | 63,156,827 |  | 8.42 s | 580 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 174.54 | 0.38 | 1.56 | **0.01** | 33 MiB |
| Q2 | filter | 283.03 | 0.67 | 2.79 | **0.46** | 33 MiB |
| Q3 | full scan | 313.53 | 1.22 | 4.91 | **0.98** | 33 MiB |
| Q4 | full scan | 234.36 | **1.48** | 5.00 | 1.57 | 34 MiB |
| Q5 | full scan | 296.59 | 4.24 | 9.26 | **4.04** | 43 MiB |
| Q6 | full scan | 497.52 | **2.56** | 8.07 | 3.30 | 39 MiB |
| Q7 | full scan | 248.83 | **0.42** | 1.58 | 0.76 | 33 MiB |
| Q8 | grouped aggregate | 284.69 | 1.02 | 3.30 | **0.51** | 33 MiB |
| Q9 | grouped aggregate | 462.83 | **6.07** | 12.87 | 6.23 | 45 MiB |
| Q10 | grouped aggregate | 613.92 | 10.88 | 22.56 | **8.35** | 46 MiB |
| Q11 | grouped aggregate | 283.63 | 2.64 | 6.34 | **2.16** | 34 MiB |
| Q12 | grouped aggregate | 283.13 | 2.91 | 7.35 | **2.26** | 35 MiB |
| Q13 | grouped aggregate | 317.31 | **3.52** | 8.95 | 3.72 | 38 MiB |
| Q14 | grouped aggregate | 324.65 | **4.92** | 12.17 | 6.47 | 43 MiB |
| Q15 | grouped aggregate | 333.18 | 4.37 | 11.18 | **3.99** | 38 MiB |
| Q16 | grouped aggregate | 375.92 | 5.40 | 11.14 | **4.41** | 44 MiB |
| Q17 | grouped aggregate | 562.00 | **9.59** | 18.95 | 9.70 | 50 MiB |
| Q18 | grouped aggregate | 421.10 | 10.32 | 18.12 | **9.91** | 50 MiB |
| Q19 | grouped aggregate | 697.76 | **23.34** | 38.55 | 30.57 | 86 MiB |
| Q20 | filter | 222.92 | 0.47 | 2.52 | **0.19** | 32 MiB |
| Q21 | filter | 281.39 | 55.28 | 127.96 | **18.12** | 62 MiB |
| Q22 | grouped aggregate | 282.23 | 45.25 | 53.81 | **19.69** | 63 MiB |
| Q23 | grouped aggregate | 253.98 | 119.15 | 197.38 | **31.69** | 87 MiB |
| Q24 | filter | 282.40 | 65.84 | 192.73 | **33.90** | 128 MiB |
| Q25 | filter | 291.57 | **2.64** | 9.65 | 4.27 | 35 MiB |
| Q26 | filter | 289.26 | **2.24** | 6.49 | 3.36 | 33 MiB |
| Q27 | filter | 291.10 | **2.64** | 11.11 | 4.29 | 36 MiB |
| Q30 | full scan | 2,295.84 | 7.52 | 10.26 | **1.91** | 34 MiB |
| Q31 | grouped aggregate | 321.38 | **4.73** | 13.91 | 4.84 | 40 MiB |
| Q32 | grouped aggregate | 324.92 | **6.14** | 18.50 | 7.04 | 58 MiB |
| Q33 | grouped aggregate | 838.73 | **36.89** | 64.62 | 63.12 | 208 MiB |
| Q34 | grouped aggregate | 829.06 | **31.30** | 86.65 | 43.49 | 152 MiB |
| Q35 | grouped aggregate | 1,081.81 | **35.66** | 88.98 | 38.70 | 180 MiB |
| Q36 | grouped aggregate | 590.14 | 5.84 | 13.28 | **4.03** | 41 MiB |
| Q37 | grouped aggregate | 535.92 | **18.48** | 70.84 | 23.05 | 119 MiB |
| Q38 | grouped aggregate | 429.95 | **5.09** | 53.17 | 7.11 | 46 MiB |
| Q39 | grouped aggregate | 282.91 | 10.01 | 36.48 | **6.32** | 62 MiB |
| Q40 | grouped aggregate | 984.82 | **44.58** | 149.82 | 57.08 | 168 MiB |
| Q41 | grouped aggregate | 320.08 | 3.34 | 14.46 | **2.44** | 45 MiB |
| Q42 | grouped aggregate | 330.91 | **2.95** | 12.76 | 4.37 | 42 MiB |
| Q43 | time bucket | 362.21 | 3.48 | 11.53 | **3.38** | 38 MiB |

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

- Code: [094d444a7e262c670793816096814634dbcdce60](https://github.com/F1nnD3v/squishdb/tree/094d444a7e262c670793816096814634dbcdce60). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2026-12-30T15:45:03+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 2.26 s | 224 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.58 s | 242 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 0.85 s | n/a |
| SquishDB | 22,170,356 |  | 1.28 s | 133 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 320.21 | **4.54** | 10.83 | 4.80 | 47 MiB |
| Q3 | join | 161.75 | 7.91 | 15.66 | **4.05** | 57 MiB |
| Q5 | join | 5,874.88 | 8.35 | 14.16 | **6.04** | 69 MiB |
| Q6 | filter | 33.96 | **1.43** | 5.23 | 1.77 | 41 MiB |
| Q10 | join | 68.51 | 7.72 | 17.01 | **7.27** | 59 MiB |
| Q12 | join | 74.74 | **3.62** | 8.66 | 4.21 | 46 MiB |
| Q13 | join | 315.54 | 14.66 | 24.37 | **10.18** | 53 MiB |
| Q14 | join | 36.92 | 2.58 | 6.94 | **2.15** | 48 MiB |
| Q16 | join | 24.51 | 4.70 | 6.00 | **3.62** | 35 MiB |
| Q18 | join | 246.96 | **6.51** | 13.97 | 6.73 | 54 MiB |
| Q19 | join | 51.74 | 3.20 | 7.96 | **2.88** | 51 MiB |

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
