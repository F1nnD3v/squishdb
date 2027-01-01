# Real workloads

`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.
[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, so DuckDB queries them.

## flights

nycflights13 0.0.3, flights table. Real data. Every flight that left New York City in 2013. NA is NULL.

```bash
python3 benchmarks/real_world.py --preset flights
```

- Code: [04f6ffab832b3785ae23f737ceabc61b9a9b6ce9](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9). Raw output: [real_flights_results.json](real_flights_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2027-01-01T21:39:49+00:00.
- Licence: CC0
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. time_hour is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://files.pythonhosted.org/packages/a1/6a/ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz, published 2020-03-05, downloaded 2027-01-01, 8,717,407 bytes, SHA-256 `d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 22,159,360 | 4.80x smaller | 0.74 s | 165 MiB |
| DuckDB | 8,925,184 | 1.93x smaller | 0.30 s | 149 MiB |
| Parquet (DuckDB) | 5,116,640 | 1.11x smaller | 0.13 s | n/a |
| SquishDB | 4,614,295 |  | 0.22 s | 57 MiB |

200 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 34.67 | **1.01** | 3.74 | 1.66 | 31 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 29.22 | 1.10 | 3.05 | **0.46** | 30 MiB |
| the same time range, BETWEEN | filter | 27.78 | 1.09 | 3.06 | **0.46** | 31 MiB |
| GROUP BY carrier | grouped aggregate | 106.41 | **1.55** | 4.53 | 1.60 | 31 MiB |
| GROUP BY tailnum | grouped aggregate | 183.52 | **2.90** | 6.46 | 4.55 | 35 MiB |
| 86400 s time buckets | time bucket | 107.20 | 3.67 | 8.38 | **3.56** | 31 MiB |
| text equality on dest | filter | 25.03 | 1.16 | 3.33 | **1.06** | 31 MiB |

## nyc-taxi

NYC TLC yellow taxi trip records, January 2024. Real data. Every row of the file, with the few trips whose timestamps lie outside the month.

```bash
python3 benchmarks/real_world.py --preset nyc-taxi
```

- Code: [04f6ffab832b3785ae23f737ceabc61b9a9b6ce9](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9). Raw output: [real_nyc-taxi_results.json](real_nyc-taxi_results.json).
- Machine: INTEL(R) XEON(R) PLATINUM 8573C, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2027-01-01T21:40:20+00:00.
- Licence: NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.
- Schema: Timestamps are INTEGER epochs in seconds. The run fails if that loses precision. tpep_pickup_datetime is the column ts. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet, published 2024-03-21, downloaded 2027-01-01, 49,961,641 bytes, SHA-256 `c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 258,113,536 | 7.64x smaller | 9.01 s | 206 MiB |
| DuckDB | 69,480,448 | 2.06x smaller | 1.26 s | 534 MiB |
| Parquet (DuckDB) | 37,818,623 | 1.12x smaller | 2.48 s | n/a |
| SquishDB | 33,767,085 |  | 1.16 s | 69 MiB |

20 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| full scan aggregate | full scan | 280.11 | **4.68** | 14.38 | 5.74 | 38 MiB |
| time range, 1/12 of the rows, >= AND <= | filter | 246.98 | 2.16 | 26.93 | **1.29** | 32 MiB |
| the same time range, BETWEEN | filter | 233.78 | 2.10 | 27.44 | **1.31** | 32 MiB |
| GROUP BY payment_type | grouped aggregate | 921.81 | **6.49** | 23.55 | 8.86 | 35 MiB |
| GROUP BY PULocationID | grouped aggregate | 1,176.19 | 9.89 | 20.56 | **7.71** | 37 MiB |
| 3600 s time buckets | time bucket | 1,240.71 | 17.37 | 50.83 | **10.09** | 41 MiB |
| text equality on store_and_fwd_flag | filter | 175.75 | 4.88 | 9.40 | **2.92** | 35 MiB |

## gharchive

GitHub Archive, 2024-01-15 from 12:00 UTC. Real data. Every public event from the start of that hour. Hours loaded: 1.

```bash
python3 benchmarks/real_world.py --preset gharchive
```

- Code: [04f6ffab832b3785ae23f737ceabc61b9a9b6ce9](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9). Raw output: [real_gharchive_results.json](real_gharchive_results.json).
- Machine: Intel(R) Xeon(R) 6975P-C, 4 logical cores, Linux-7.0.0-1021-aws-x86_64-with-glibc2.43, 2027-01-01T21:40:11+00:00.
- Licence: No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of GH Archive cover its website and code.
- Schema: created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the JSON events. It leaves out user names, commit messages and e-mail addresses. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://data.gharchive.org/2024-01-15-12.json.gz, published 2024-01-15, downloaded 2027-01-01, 123,277,778 bytes, SHA-256 `0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 20,918,272 | 4.15x smaller | 0.38 s | 193 MiB |
| DuckDB | 7,876,608 | 1.56x smaller | 0.22 s | 134 MiB |
| Parquet (DuckDB) | 5,161,241 | 1.02x smaller | 0.24 s | n/a |
| SquishDB | 5,038,505 |  | 0.16 s | 41 MiB |

50 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| count events and actors | full scan | 71.88 | **3.48** | 8.51 | 4.02 | 38 MiB |
| sum of pushed commits | filter | 19.40 | 1.67 | 4.07 | **1.27** | 31 MiB |
| repository name search | filter | 25.39 | 8.74 | 31.18 | **4.51** | 41 MiB |
| events by type | grouped aggregate | 141.23 | 9.21 | 20.24 | **8.61** | 46 MiB |
| pull request and issue actions | grouped aggregate | 22.13 | 1.94 | 3.93 | **0.80** | 30 MiB |
| top repositories by events | grouped aggregate | 112.54 | **11.34** | 29.38 | 12.77 | 61 MiB |
| top repositories by stars | grouped aggregate | 15.30 | 5.17 | 12.34 | **1.72** | 42 MiB |
| events per minute | time bucket | 64.18 | 1.87 | 3.69 | **1.64** | 31 MiB |

## clickbench

ClickBench hits, athena_partitioned files. Real data. Files in order, 1 of 100, each with 1,000,000 consecutive rows and all 105 columns. File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.

Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries and a different procedure.

```bash
python3 benchmarks/real_world.py --preset clickbench
```

- Code: [04f6ffab832b3785ae23f737ceabc61b9a9b6ce9](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9). Raw output: [real_clickbench_results.json](real_clickbench_results.json).
- Machine: AMD EPYC 9V74 80-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2027-01-01T21:39:59+00:00.
- Licence: CC BY-NC-SA 4.0 (the licence of the ClickBench repository)
- Schema: EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.
- Source: https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet, published 2022-07-03, downloaded 2027-01-01, 122,446,530 bytes, SHA-256 `fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d`.
- Source: https://raw.githubusercontent.com/ClickHouse/ClickBench/b5b34de45f98d216153494eea07b1620b5c343c2/duckdb/queries.sql, published 2022-11-15, downloaded 2027-01-01, 8,272 bytes, SHA-256 `274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6`.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 645,455,872 | 10.30x smaller | 16.72 s | 456 MiB |
| DuckDB | 153,890,816 | 2.46x smaller | 3.26 s | 1,382 MiB |
| Parquet (DuckDB) | 73,635,883 | 1.18x smaller | 4.28 s | n/a |
| SquishDB | 62,661,183 |  | 3.28 s | 92 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | full scan | 180.94 | 0.40 | 1.54 | **0.01** | 32 MiB |
| Q2 | filter | 287.26 | 0.63 | 3.16 | **0.45** | 32 MiB |
| Q3 | full scan | 318.52 | 1.21 | 5.09 | **0.95** | 33 MiB |
| Q4 | full scan | 240.54 | **1.44** | 5.08 | 1.54 | 33 MiB |
| Q5 | full scan | 307.02 | 4.29 | 9.85 | **3.78** | 43 MiB |
| Q6 | full scan | 505.34 | **2.63** | 9.00 | 3.12 | 38 MiB |
| Q7 | full scan | 253.70 | 0.54 | 1.60 | **0.37** | 32 MiB |
| Q8 | grouped aggregate | 287.95 | 1.02 | 3.30 | **0.48** | 33 MiB |
| Q9 | grouped aggregate | 467.55 | 6.22 | 13.48 | **6.08** | 45 MiB |
| Q10 | grouped aggregate | 632.39 | 12.11 | 22.90 | **8.39** | 47 MiB |
| Q11 | grouped aggregate | 289.76 | 2.72 | 6.59 | **1.98** | 34 MiB |
| Q12 | grouped aggregate | 289.99 | 2.99 | 7.64 | **2.09** | 35 MiB |
| Q13 | grouped aggregate | 323.36 | 3.82 | 9.44 | **3.24** | 37 MiB |
| Q14 | grouped aggregate | 329.78 | **5.51** | 12.91 | 6.24 | 43 MiB |
| Q15 | grouped aggregate | 338.40 | 4.54 | 11.27 | **3.76** | 38 MiB |
| Q16 | grouped aggregate | 381.57 | 5.71 | 11.11 | **4.29** | 43 MiB |
| Q17 | grouped aggregate | 567.24 | 10.32 | 19.19 | **9.20** | 50 MiB |
| Q18 | grouped aggregate | 427.86 | 10.13 | 18.11 | **9.87** | 51 MiB |
| Q19 | grouped aggregate | 709.18 | **22.86** | 38.64 | 30.39 | 90 MiB |
| Q20 | filter | 229.20 | 0.47 | 2.59 | **0.20** | 32 MiB |
| Q21 | filter | 286.02 | 54.68 | 127.10 | **12.03** | 62 MiB |
| Q22 | grouped aggregate | 287.77 | 45.83 | 55.20 | **13.15** | 63 MiB |
| Q23 | grouped aggregate | 260.58 | 126.40 | 214.50 | **26.75** | 87 MiB |
| Q24 | filter | 288.68 | 65.63 | 197.76 | **25.53** | 134 MiB |
| Q25 | filter | 295.21 | **2.71** | 10.26 | 4.18 | 35 MiB |
| Q26 | filter | 294.32 | **2.27** | 7.27 | 3.18 | 33 MiB |
| Q27 | filter | 295.53 | **2.60** | 10.17 | 4.15 | 35 MiB |
| Q30 | full scan | 2,259.57 | 7.42 | 10.17 | **1.95** | 34 MiB |
| Q31 | grouped aggregate | 327.36 | 5.15 | 14.14 | **4.67** | 40 MiB |
| Q32 | grouped aggregate | 329.06 | **6.41** | 20.08 | 6.93 | 58 MiB |
| Q33 | grouped aggregate | 844.46 | **37.96** | 64.81 | 67.87 | 186 MiB |
| Q34 | grouped aggregate | 828.23 | **31.91** | 87.45 | 53.82 | 161 MiB |
| Q35 | grouped aggregate | 1,091.19 | **35.98** | 88.98 | 38.47 | 166 MiB |
| Q36 | grouped aggregate | 593.59 | 5.77 | 11.05 | **3.95** | 41 MiB |
| Q37 | grouped aggregate | 537.61 | **18.81** | 72.37 | 25.15 | 113 MiB |
| Q38 | grouped aggregate | 432.82 | **4.96** | 53.45 | 7.28 | 47 MiB |
| Q39 | grouped aggregate | 290.00 | 10.11 | 36.76 | **5.84** | 63 MiB |
| Q40 | grouped aggregate | 985.16 | **44.91** | 151.08 | 57.75 | 171 MiB |
| Q41 | grouped aggregate | 319.95 | 3.27 | 15.64 | **2.39** | 46 MiB |
| Q42 | grouped aggregate | 334.59 | **2.95** | 12.84 | 4.39 | 43 MiB |
| Q43 | time bucket | 366.45 | 3.41 | 11.55 | **3.40** | 39 MiB |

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

- Code: [04f6ffab832b3785ae23f737ceabc61b9a9b6ce9](https://github.com/F1nnD3v/squishdb/tree/04f6ffab832b3785ae23f737ceabc61b9a9b6ce9). Raw output: [real_tpch_results.json](real_tpch_results.json).
- Machine: AMD EPYC 9V45 96-Core Processor, 4 logical cores, Linux-7.0.0-1024-azure-x86_64-with-glibc2.43, 2027-01-01T21:39:52+00:00.
- Licence: Generated on this machine. The extension has the MIT licence of DuckDB.
- Schema: Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT.

| Storage | Bytes | SquishDB is | Load, median | Load, peak memory |
|---|---:|---:|---:|---:|
| SQLite | 97,320,960 | 4.39x smaller | 2.38 s | 233 MiB |
| DuckDB | 28,848,128 | 1.30x smaller | 0.68 s | 240 MiB |
| Parquet (DuckDB) | 23,558,524 | 1.06x smaller | 1.03 s | n/a |
| SquishDB | 22,170,356 |  | 0.74 s | 93 MiB |

9 samples per query and engine.

| Query | Kind | SQLite | DuckDB | Parquet (DuckDB) | SquishDB | SquishDB peak memory |
|---|---|---:|---:|---:|---:|---:|
| Q1 | grouped aggregate | 379.16 | 6.00 | 13.49 | **5.66** | 47 MiB |
| Q3 | join | 193.24 | 10.37 | 18.69 | **5.07** | 57 MiB |
| Q5 | join | 6,649.83 | 9.96 | 18.84 | **7.09** | 69 MiB |
| Q6 | filter | 41.53 | **1.85** | 6.41 | 2.09 | 42 MiB |
| Q10 | join | 83.52 | 9.10 | 20.42 | **8.81** | 59 MiB |
| Q12 | join | 86.93 | **4.19** | 11.40 | 4.68 | 46 MiB |
| Q13 | join | 369.16 | 16.82 | 29.09 | **10.96** | 53 MiB |
| Q14 | join | 42.81 | 3.29 | 9.32 | **2.61** | 48 MiB |
| Q16 | join | 28.80 | 5.92 | 7.56 | **4.00** | 35 MiB |
| Q18 | join | 288.62 | **7.73** | 16.66 | 7.89 | 51 MiB |
| Q19 | join | 59.12 | 3.81 | 9.87 | **3.27** | 51 MiB |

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
