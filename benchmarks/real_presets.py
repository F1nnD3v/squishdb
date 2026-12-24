"""
Data sources and queries of the presets in real_world.py.

Every query runs with the same meaning in all engines. The SQL here is written in one dialect, and
dialect() turns it into the text for one engine. A query with `unsupported` needs SQL that SquishDB
does not have. real_world.py checks that SquishDB still rejects it, and does not time it anywhere.
"""

import re
from dataclasses import dataclass, field
from datetime import date

FLIGHTS_URL = ("https://files.pythonhosted.org/packages/a1/6a/"
               "ce6fe2de399a54e1fc4c4b60c61987854974b936bab6d0f6444bc76939db/nycflights13-0.0.3.tar.gz")
TAXI_URL = "https://d37ci6vzurychx.cloudfront.net/trip-data/yellow_tripdata_2024-01.parquet"
CLICKBENCH_COMMIT = "b5b34de45f98d216153494eea07b1620b5c343c2"
CLICKBENCH_QUERIES = {
    "url": f"https://raw.githubusercontent.com/ClickHouse/ClickBench/{CLICKBENCH_COMMIT}/duckdb/queries.sql",
    "published": "2022-11-15",
    "bytes": None,
    "sha256": "274ffe1c4f83baad2fc177bbb6773bbdab0db779faeb2970de8cc531292a5dc6",
}
CLICKBENCH_LICENCE = "CC BY-NC-SA 4.0 (the licence of the ClickBench repository)"
GHARCHIVE_DAY = "2024-01-15"
GHARCHIVE_FIRST_HOUR = 12

SECONDS = {"s": 1, "ms": 1_000, "us": 1_000_000, "ns": 1_000_000_000}


@dataclass
class Query:
    name: str
    kind: str  # full scan, filter, grouped aggregate, time bucket or join
    sql: str
    approx: tuple = ()  # aliased SUM and AVG columns, which allow the float tolerance
    rewrites: list = field(default_factory=list)
    unsupported: str = ""  # what SquishDB lacks
    source: str = ""  # where the original text is, if the report must not copy the SQL


def dialect(sql, engine):
    """`//` is integer division, LIKE ignores case and BUCKET rounds a timestamp down."""
    if engine == "squishdb":
        sql = re.sub(r"BUCKET\((\w+), (\d+)\)", r"TIME_BUCKET(\2, \1)", sql)
    else:
        sql = re.sub(r"BUCKET\((\w+), (\d+)\)", r"(\1 // \2 * \2)", sql)
    if engine in ("duckdb", "parquet"):
        return sql.replace(" LIKE ", " ILIKE ")
    return sql.replace("//", "/")


def days(iso):
    """DATE columns become the number of days since 1970-01-01."""
    return (date.fromisoformat(iso) - date(1970, 1, 1)).days


# ---------------------------------------------------------------------------
# One table with a timestamp: flights, taxi trips and ticks
# ---------------------------------------------------------------------------

def time_series_queries(cfg, table, lo, hi, eq_value):
    v = cfg["value_col"]
    total = f", SUM({cfg['sum_col']})" if cfg.get("sum_col") else ""
    window = f"SELECT COUNT(*), AVG({v}), MIN({v}), MAX({v}) FROM {table} WHERE "
    bucket = f"BUCKET(ts, {cfg['bucket_s'] * SECONDS[cfg['ts_unit']]})"
    out = [
        Query("full scan aggregate", "full scan", f"SELECT COUNT(*), AVG({v}){total} FROM {table}"),
        Query("time range, 1/12 of the rows, >= AND <=", "filter", f"{window}ts >= {lo} AND ts <= {hi}"),
        Query("the same time range, BETWEEN", "filter", f"{window}ts BETWEEN {lo} AND {hi}"),
        *(Query(f"GROUP BY {cfg[g]}", "grouped aggregate",
                f"SELECT {cfg[g]}, COUNT(*), AVG({v}) FROM {table} GROUP BY {cfg[g]}")
          for g in ("group_low", "group_high") if cfg.get(g)),
        Query(f"{cfg['bucket_s']} s time buckets", "time bucket",
              f"SELECT {bucket} AS bucket, COUNT(*), AVG({v}), MIN({v}), MAX({v}) FROM {table} GROUP BY {bucket}"),
    ]
    if eq_value is not None:
        literal = eq_value.replace("'", "''")
        out.append(Query(f"text equality on {cfg['eq_col']}", "filter",
                         f"SELECT COUNT(*), AVG({v}) FROM {table} WHERE {cfg['eq_col']} = '{literal}'"))
    return out


# ---------------------------------------------------------------------------
# GitHub Archive
# ---------------------------------------------------------------------------

GHARCHIVE_QUERIES = [
    Query("count events and actors", "full scan", "SELECT COUNT(*), COUNT(DISTINCT actor_id), MIN(ts), MAX(ts) FROM events"),
    Query("sum of pushed commits", "filter", "SELECT COUNT(*), SUM(push_commits) FROM events WHERE type = 'PushEvent'"),
    Query("repository name search", "filter", "SELECT COUNT(*), COUNT(DISTINCT repo_id) FROM events WHERE repo_name LIKE '%rust%'"),
    Query("events by type", "grouped aggregate",
          "SELECT type, COUNT(*) AS n, COUNT(DISTINCT repo_id) AS repos FROM events GROUP BY type ORDER BY n DESC, type"),
    Query("pull request and issue actions", "grouped aggregate",
          "SELECT type, action, COUNT(*) AS n FROM events WHERE type IN ('PullRequestEvent', 'IssuesEvent') "
          "GROUP BY type, action ORDER BY type, action"),
    Query("top repositories by events", "grouped aggregate",
          "SELECT repo_name, COUNT(*) AS n FROM events GROUP BY repo_name ORDER BY n DESC, repo_name LIMIT 20"),
    Query("top repositories by stars", "grouped aggregate",
          "SELECT repo_name, COUNT(*) AS n FROM events WHERE type = 'WatchEvent' "
          "GROUP BY repo_name ORDER BY n DESC, repo_name LIMIT 20"),
    Query("events per minute", "time bucket",
          "SELECT BUCKET(ts, 60) AS bucket, COUNT(*), SUM(push_commits) FROM events GROUP BY BUCKET(ts, 60)"),
]


# ---------------------------------------------------------------------------
# ClickBench
# ---------------------------------------------------------------------------

def clickbench_queries(text):
    """Adapt the 43 ClickBench queries for DuckDB. The file has a non-commercial share-alike licence,
    so this repository and the reports hold the changes and a link, never the queries."""
    lines = [line.strip().rstrip(";") for line in text.splitlines() if line.strip()]
    out = []
    for n, sql in enumerate(lines, start=1):
        rewrites = []

        def rewrite(pattern, replacement, note):
            nonlocal sql
            changed = re.sub(pattern, replacement, sql)
            if changed != sql:
                rewrites.append(note)
            sql = changed

        rewrite(r"'(\d{4}-\d\d-\d\d)'", lambda m: str(days(m[1])), "date literals are days since 1970-01-01")
        rewrite(r"extract\(minute FROM EventTime\)", "EventTime // 60 - EventTime // 3600 * 60",
                "integer arithmetic replaces extract(minute)")
        rewrite(r"DATE_TRUNC\('minute', EventTime\)", "BUCKET(EventTime, 60)",
                "TIME_BUCKET or integer division replaces DATE_TRUNC")
        if " LIKE " in sql:
            rewrites.append("LIKE ignores case")
        # Tied rows would make the result depend on the engine, so the group keys decide ties.
        group = re.search(r"GROUP BY (.+?)(?= HAVING| ORDER BY| LIMIT|$)", sql)
        tie = group[1] if group else {24: "WatchID", 25: "SearchPhrase"}.get(n)
        if tie and re.search(r" ORDER BY | LIMIT ", sql):
            joiner = f", {tie}" if " ORDER BY " in sql else f" ORDER BY {tie}"
            head, limit, tail = sql.partition(" LIMIT ")
            sql = head + joiner + limit + tail
            rewrites.append("ORDER BY has more columns to decide ties")
        missing = [f"no {f} function" for f in ("REGEXP_REPLACE", "STRLEN") if f in sql]
        kind = ("time bucket" if "BUCKET(" in sql else "grouped aggregate" if group
                else "filter" if " WHERE " in sql else "full scan")
        out.append(Query(f"Q{n}", kind, sql, rewrites=rewrites, unsupported=" and ".join(missing),
                         source=f"{CLICKBENCH_QUERIES['url']} line {n}"))
    return out


# ---------------------------------------------------------------------------
# TPC-H subset
# ---------------------------------------------------------------------------

REVENUE = "SUM(l_extendedprice * (1 - l_discount)) AS revenue"
EXPLICIT_JOINS = "JOIN ... ON replaces the comma joins"
DATES = "dates are days since 1970-01-01"
NO_SCALAR = "no scalar subqueries"
NO_EXISTS = "no EXISTS"
NO_EXTRACT = "no EXTRACT or other date functions"
SCALAR_PROBE = "SELECT COUNT(*) FROM supplier WHERE s_acctbal = (SELECT MAX(s_acctbal) FROM supplier)"
EXISTS_PROBE = "SELECT COUNT(*) FROM orders WHERE EXISTS (SELECT * FROM lineitem WHERE l_orderkey = o_orderkey)"
EXTRACT_PROBE = "SELECT EXTRACT(year FROM o_orderdate) FROM orders"


def _tpch(n, kind, sql, approx=(), rewrites=()):
    return Query(f"Q{n}", kind, " ".join(sql.split()), approx, list(rewrites))


def _tpch_unsupported(n, reason, probe):
    return Query(f"Q{n}", "join", probe, unsupported=reason)


TPCH_QUERIES = [
    _tpch(1, "grouped aggregate", f"""
        SELECT l_returnflag, l_linestatus, SUM(l_quantity) AS sum_qty, SUM(l_extendedprice) AS sum_base_price,
            SUM(l_extendedprice * (1 - l_discount)) AS sum_disc_price,
            SUM(l_extendedprice * (1 - l_discount) * (1 + l_tax)) AS sum_charge,
            AVG(l_quantity) AS avg_qty, AVG(l_extendedprice) AS avg_price, AVG(l_discount) AS avg_disc,
            COUNT(*) AS count_order
        FROM lineitem WHERE l_shipdate <= {days('1998-09-02')}
        GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus""",
          ("sum_qty", "sum_base_price", "sum_disc_price", "sum_charge", "avg_qty", "avg_price", "avg_disc"), [DATES]),
    _tpch_unsupported(2, NO_SCALAR, SCALAR_PROBE),
    _tpch(3, "join", f"""
        SELECT l_orderkey, {REVENUE}, o_orderdate, o_shippriority
        FROM customer JOIN orders ON c_custkey = o_custkey JOIN lineitem ON l_orderkey = o_orderkey
        WHERE c_mktsegment = 'BUILDING' AND o_orderdate < {days('1995-03-15')} AND l_shipdate > {days('1995-03-15')}
        GROUP BY l_orderkey, o_orderdate, o_shippriority
        ORDER BY revenue DESC, o_orderdate LIMIT 10""", ("revenue",), [EXPLICIT_JOINS, DATES]),
    _tpch_unsupported(4, NO_EXISTS, EXISTS_PROBE),
    _tpch(5, "join", f"""
        SELECT n_name, {REVENUE}
        FROM customer JOIN orders ON c_custkey = o_custkey JOIN lineitem ON l_orderkey = o_orderkey
            JOIN supplier ON l_suppkey = s_suppkey AND c_nationkey = s_nationkey
            JOIN nation ON s_nationkey = n_nationkey JOIN region ON n_regionkey = r_regionkey
        WHERE r_name = 'ASIA' AND o_orderdate >= {days('1994-01-01')} AND o_orderdate < {days('1995-01-01')}
        GROUP BY n_name ORDER BY revenue DESC""", ("revenue",), [EXPLICIT_JOINS, DATES]),
    _tpch(6, "filter", f"""
        SELECT SUM(l_extendedprice * l_discount) AS revenue FROM lineitem
        WHERE l_shipdate >= {days('1994-01-01')} AND l_shipdate < {days('1995-01-01')}
            AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24""", ("revenue",), [DATES]),
    *(_tpch_unsupported(n, NO_EXTRACT, EXTRACT_PROBE) for n in (7, 8, 9)),
    _tpch(10, "join", f"""
        SELECT c_custkey, c_name, {REVENUE}, c_acctbal, n_name, c_address, c_phone, c_comment
        FROM customer JOIN orders ON c_custkey = o_custkey JOIN lineitem ON l_orderkey = o_orderkey
            JOIN nation ON c_nationkey = n_nationkey
        WHERE o_orderdate >= {days('1993-10-01')} AND o_orderdate < {days('1994-01-01')} AND l_returnflag = 'R'
        GROUP BY c_custkey, c_name, c_acctbal, c_phone, n_name, c_address, c_comment
        ORDER BY revenue DESC LIMIT 20""", ("revenue",), [EXPLICIT_JOINS, DATES]),
    _tpch_unsupported(11, NO_SCALAR, SCALAR_PROBE),
    _tpch(12, "join", f"""
        SELECT l_shipmode,
            SUM(CASE WHEN o_orderpriority = '1-URGENT' OR o_orderpriority = '2-HIGH' THEN 1 ELSE 0 END) AS high_line_count,
            SUM(CASE WHEN o_orderpriority <> '1-URGENT' AND o_orderpriority <> '2-HIGH' THEN 1 ELSE 0 END) AS low_line_count
        FROM orders JOIN lineitem ON o_orderkey = l_orderkey
        WHERE l_shipmode IN ('MAIL', 'SHIP') AND l_commitdate < l_receiptdate AND l_shipdate < l_commitdate
            AND l_receiptdate >= {days('1994-01-01')} AND l_receiptdate < {days('1995-01-01')}
        GROUP BY l_shipmode ORDER BY l_shipmode""", rewrites=[EXPLICIT_JOINS, DATES]),
    _tpch(13, "join", """
        SELECT c_count, COUNT(*) AS custdist FROM (
            SELECT c_custkey, COUNT(o_orderkey) AS c_count
            FROM customer LEFT JOIN orders ON c_custkey = o_custkey AND o_comment NOT LIKE '%special%requests%'
            GROUP BY c_custkey) AS c_orders
        GROUP BY c_count ORDER BY custdist DESC, c_count DESC""",
          rewrites=["the column alias is inside the subquery"]),
    _tpch(14, "join", f"""
        SELECT 100.00 * SUM(CASE WHEN p_type LIKE 'PROMO%' THEN l_extendedprice * (1 - l_discount) ELSE 0 END)
            / SUM(l_extendedprice * (1 - l_discount)) AS promo_revenue
        FROM lineitem JOIN part ON l_partkey = p_partkey
        WHERE l_shipdate >= {days('1995-09-01')} AND l_shipdate < {days('1995-10-01')}""",
          ("promo_revenue",), [EXPLICIT_JOINS, DATES]),
    _tpch_unsupported(15, NO_SCALAR, SCALAR_PROBE),
    _tpch(16, "join", """
        SELECT p_brand, p_type, p_size, COUNT(DISTINCT ps_suppkey) AS supplier_cnt
        FROM partsupp JOIN part ON p_partkey = ps_partkey
        WHERE p_brand <> 'Brand#45' AND p_type NOT LIKE 'MEDIUM POLISHED%'
            AND p_size IN (49, 14, 23, 45, 19, 3, 36, 9)
            AND ps_suppkey NOT IN (SELECT s_suppkey FROM supplier WHERE s_comment LIKE '%Customer%Complaints%')
        GROUP BY p_brand, p_type, p_size ORDER BY supplier_cnt DESC, p_brand, p_type, p_size""",
          rewrites=[EXPLICIT_JOINS]),
    _tpch_unsupported(17, NO_SCALAR, SCALAR_PROBE),
    _tpch(18, "join", """
        SELECT c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice, SUM(l_quantity) AS quantity
        FROM customer JOIN orders ON c_custkey = o_custkey JOIN lineitem ON o_orderkey = l_orderkey
        WHERE o_orderkey IN (SELECT l_orderkey FROM lineitem GROUP BY l_orderkey HAVING SUM(l_quantity) > 300)
        GROUP BY c_name, c_custkey, o_orderkey, o_orderdate, o_totalprice
        ORDER BY o_totalprice DESC, o_orderdate LIMIT 100""", ("quantity",), [EXPLICIT_JOINS]),
    _tpch(19, "join", f"""
        SELECT {REVENUE} FROM lineitem JOIN part ON p_partkey = l_partkey
        WHERE l_shipmode IN ('AIR', 'AIR REG') AND l_shipinstruct = 'DELIVER IN PERSON' AND (
            (p_brand = 'Brand#12' AND p_container IN ('SM CASE', 'SM BOX', 'SM PACK', 'SM PKG')
                AND l_quantity >= 1 AND l_quantity <= 11 AND p_size BETWEEN 1 AND 5)
            OR (p_brand = 'Brand#23' AND p_container IN ('MED BAG', 'MED BOX', 'MED PKG', 'MED PACK')
                AND l_quantity >= 10 AND l_quantity <= 20 AND p_size BETWEEN 1 AND 10)
            OR (p_brand = 'Brand#34' AND p_container IN ('LG CASE', 'LG BOX', 'LG PACK', 'LG PKG')
                AND l_quantity >= 20 AND l_quantity <= 30 AND p_size BETWEEN 1 AND 15))""",
          ("revenue",), [EXPLICIT_JOINS, "conditions common to all OR branches are outside the OR"]),
    _tpch_unsupported(20, NO_SCALAR, SCALAR_PROBE),
    _tpch_unsupported(21, NO_EXISTS, EXISTS_PROBE),
    _tpch_unsupported(22, f"{NO_SCALAR} and {NO_EXISTS}", SCALAR_PROBE),
]


# ---------------------------------------------------------------------------
# Presets
# ---------------------------------------------------------------------------

EPOCHS = "Timestamps are INTEGER epochs in {}. The run fails if that loses precision. "
NUMBERS = "Integers, booleans and dates (days since 1970-01-01) are INTEGER, floats and decimals are REAL, text is TEXT."

PRESETS = {
    "flights": {
        "dataset": "nycflights13 0.0.3, flights table",
        "data_kind": "real",
        "licence": "CC0",
        "selection": "Every flight that left New York City in 2013. NA is NULL.",
        "schema_mapping": EPOCHS.format("seconds") + "time_hour is the column ts. " + NUMBERS,
        "sources": [{"url": FLIGHTS_URL, "published": "2020-03-05", "bytes": 8_717_407,
                     "sha256": "d9ef2f5cf1bebca7e30b4daf69dcd7a8fd71f25b7196f5dc489879ad7e3e8a37"}],
        "rounds": 10, "samples": 20,
        "table": "flights", "ts_col": "time_hour", "ts_unit": "s", "group_low": "carrier", "group_high": "tailnum",
        "value_col": "arr_delay", "sum_col": "distance", "eq_col": "dest", "bucket_s": 86_400,
    },
    "nyc-taxi": {
        "dataset": "NYC TLC yellow taxi trip records, January 2024",
        "data_kind": "real",
        "licence": "NYC.gov terms of use, no separate data licence. The TLC does not guarantee accuracy or completeness.",
        "selection": "Every row of the file, with the few trips whose timestamps lie outside the month.",
        "schema_mapping": EPOCHS.format("seconds") + "tpep_pickup_datetime is the column ts. " + NUMBERS,
        "sources": [{"url": TAXI_URL, "published": "2024-03-21", "bytes": 49_961_641,
                     "sha256": "c4d59da7bbc8abaeeeb1727947ee93d9891a71acb42854bd80db1571b2030510"}],
        "rounds": 5, "samples": 4,
        "table": "trips", "ts_col": "tpep_pickup_datetime", "ts_unit": "s", "group_low": "payment_type",
        "group_high": "PULocationID", "value_col": "fare_amount", "sum_col": "trip_distance",
        "eq_col": "store_and_fwd_flag", "bucket_s": 3_600,
    },
    "ticks": {
        "dataset": "Local tick export",
        "data_kind": "local",
        "licence": "Not checked. Broker exports are usually not redistributable, so this preset only reads --file.",
        "selection": "Every row of the local file.",
        "schema_mapping": EPOCHS.format("--ts-unit") + "The timestamp is the column ts. " + NUMBERS,
        "sources": [],
        "rounds": 5, "samples": 10,
        "table": "ticks", "ts_col": "time", "ts_unit": "ms", "value_col": "bid", "bucket_s": 60,
    },
    "clickbench": {
        "dataset": "ClickBench hits, athena_partitioned files",
        "data_kind": "real",
        "licence": CLICKBENCH_LICENCE,
        "selection": "Files in order, {scale} of 100, each with 1,000,000 consecutive rows and all 105 columns. "
                     "File 0 covers about one day and 7 counters, so filters keep other shares than in the full table.",
        "schema_mapping": "EventTime stays in seconds and EventDate in days. The BYTE_ARRAY columns are UTF-8 TEXT. " + NUMBERS,
        "disclaimer": "Derived from ClickBench and not a ClickBench result. It uses a part of the data, changed queries "
                      "and a different procedure.",
        "sources": [{"url": "https://datasets.clickhouse.com/hits_compatible/athena_partitioned/hits_0.parquet",
                     "published": "2022-07-03", "bytes": 122_446_530,
                     "sha256": "fa134fe101e68324e0de851146fda69624f5cbb707d387141d1c2a88a219a16d"}],
        "rounds": 3, "samples": 3,
    },
    "tpch": {
        "dataset": "TPC-H tables from the dbgen of DuckDB's tpch extension",
        "data_kind": "generated",
        "licence": "Generated on this machine. The extension has the MIT licence of DuckDB.",
        "selection": "All eight tables at scale factor {scale}, with the fixed dbgen seed. No keys and no indexes.",
        "schema_mapping": NUMBERS,
        "disclaimer": "Derived from TPC-H and not comparable to published TPC-H results. It runs 11 of the 22 queries, "
                      "with fixed parameters, no refresh functions and no throughput test.",
        "sources": [],
        "scale": 0.1, "rounds": 3, "samples": 3,
    },
    "gharchive": {
        "dataset": f"GitHub Archive, {GHARCHIVE_DAY} from {GHARCHIVE_FIRST_HOUR}:00 UTC",
        "data_kind": "real",
        "licence": "No licence for the event data. GitHub's terms cover it. The CC BY 4.0 and MIT licences of "
                   "GH Archive cover its website and code.",
        "selection": "Every public event from the start of that hour. Hours loaded: {scale}.",
        "schema_mapping": "created_at is the column ts, an INTEGER epoch in seconds. The table has 10 fields of the "
                          "JSON events. It leaves out user names, commit messages and e-mail addresses. " + NUMBERS,
        "sources": [{"url": f"https://data.gharchive.org/{GHARCHIVE_DAY}-{GHARCHIVE_FIRST_HOUR}.json.gz",
                     "published": GHARCHIVE_DAY, "bytes": 123_277_778,
                     "sha256": "0212afd8187544d465fe87a51668c54a91a2a2b3ebe925635c0635daa58ba143"}],
        "rounds": 10, "samples": 5,
    },
}
