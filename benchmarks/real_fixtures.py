"""
Small source files with the format and the columns of the real datasets, made from a fixed seed.
real_world.py --fixture runs the whole pipeline on them in CI. Their values are invented.
"""

import gzip
import json
import random
from datetime import datetime, timedelta, timezone

import pyarrow as pa
import pyarrow.parquet as pq

ROWS = 5_000
START = datetime(2024, 1, 15, 12)


def _maybe(rng, value, share=0.05):
    return None if rng.random() < share else value


def flights(path, rng):
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write("year,arr_delay,carrier,tailnum,dest,distance,time_hour\n")
        for i in range(ROWS):
            hour = datetime(2013, 1, 1) + timedelta(hours=i * 8760 // ROWS)
            cells = (hour.year, _maybe(rng, rng.randint(-60, 300)), rng.choice(["UA", "B6", "EV", "DL"]),
                     _maybe(rng, f"N{rng.randint(1, 400)}"), rng.choice(["ATL", "ORD", "ORD", "LAX"]),
                     rng.randint(80, 4983), f"{hour:%Y-%m-%dT%H:%M:%SZ}")
            f.write(",".join("NA" if c is None else str(c) for c in cells) + "\n")


def taxi(path, rng):
    pickup = sorted(START + timedelta(seconds=rng.randint(0, 86_400 * 30)) for _ in range(ROWS))
    pickup[0] = datetime(2002, 12, 31, 22, 59, 39)  # the real file has such outliers too
    pq.write_table(pa.table({
        "tpep_pickup_datetime": pa.array(pickup, pa.timestamp("us")),
        "tpep_dropoff_datetime": pa.array([t + timedelta(seconds=rng.randint(60, 3600)) for t in pickup], pa.timestamp("us")),
        "passenger_count": pa.array([_maybe(rng, rng.randint(0, 6)) for _ in pickup], pa.int64()),
        "trip_distance": [round(rng.expovariate(0.3), 2) for _ in pickup],
        "store_and_fwd_flag": pa.array([_maybe(rng, rng.choice("NNNNNNNY")) for _ in pickup], pa.large_string()),
        "PULocationID": pa.array([rng.randint(1, 265) for _ in pickup], pa.int32()),
        "payment_type": [rng.randint(0, 4) for _ in pickup],
        "fare_amount": [round(rng.uniform(-10, 120), 2) for _ in pickup],
    }), path)


def ticks(path, rng):
    price, t = 2000.0, START
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write("time,bid,ask\n")
        for _ in range(ROWS):
            t += timedelta(milliseconds=rng.randint(1, 2000))
            price = round(price + rng.uniform(-0.3, 0.3), 2)
            f.write(f"{t:%Y-%m-%d %H:%M:%S}.{t.microsecond // 1000:03},{price:.2f},{price + 0.12:.2f}\n")


def gharchive(path, rng):
    kinds = ["PushEvent"] * 6 + ["WatchEvent", "PullRequestEvent", "IssuesEvent", "CreateEvent"]
    with open(path, "wb") as raw, gzip.GzipFile(filename="", fileobj=raw, mode="wb", mtime=0) as f:
        for i in range(ROWS):
            kind, repo = rng.choice(kinds), int(rng.paretovariate(1.0)) % 500
            payload = {"PushEvent": {"size": rng.randint(0, 20)}, "CreateEvent": {"ref_type": "branch"}}.get(
                kind, {"action": rng.choice(["opened", "closed"])})
            event = {"id": str(34_829_531_369 + i), "type": kind, "actor": {"id": rng.randint(1, 900), "login": "omitted"},
                     "repo": {"id": repo, "name": f"example/{rng.choice(['Rust', 'go']) if repo % 9 else 'rust'}-{repo}"},
                     "payload": payload, "public": True,
                     "created_at": f"{START + timedelta(seconds=i * 3600 // ROWS):%Y-%m-%dT%H:%M:%SZ}"}
            if i % 4 == 0:
                event["org"] = {"id": repo}
            f.write(json.dumps(event).encode() + b"\n")


def clickbench(path, rng):
    """The columns that the ClickBench queries read, with the physical types of the real files."""
    second = int(datetime(2013, 7, 14, 20, tzinfo=timezone.utc).timestamp())
    urls = ["", "http://example.com/a", "http://google.example/x", "https://www.google.com/s", "http://\u043f\u0440.example/"]
    text = {"URL": urls, "Referer": urls, "Title": ["", "Google news", "example"], "MobilePhoneModel": ["", "", "iPad", "X1"],
            "SearchPhrase": ["", "", "", "rust database", "\u043a\u0430\u0440\u0442\u0430", "sql"]}
    small = {"AdvEngineID": 4, "IsRefresh": 2, "DontCountHits": 2, "IsLink": 2, "IsDownload": 2, "TraficSourceID": 8,
             "SearchEngineID": 4, "MobilePhone": 5, "ResolutionWidth": 1920, "WindowClientWidth": 40, "WindowClientHeight": 30}
    columns = {
        "WatchID": pa.array(rng.sample(range(2**62), ROWS), pa.int64()),
        "EventTime": pa.array([second + i * 7 for i in range(ROWS)], pa.int64()),
        "EventDate": pa.array([15_901 - (i < 2_000) for i in range(ROWS)], pa.uint16()),
        "CounterID": pa.array([rng.choice([62, 62, 38, 1]) for _ in range(ROWS)], pa.int32()),
        "UserID": pa.array([rng.choice([435090932899640449, *range(1, 700)]) for _ in range(ROWS)], pa.int64()),
        "ClientIP": pa.array([rng.randint(-2**31, -2**31 + 900) for _ in range(ROWS)], pa.int32()),
        "RegionID": pa.array([rng.randint(1, 60) for _ in range(ROWS)], pa.int32()),
        "RefererHash": pa.array([rng.choice([3594120000172545465, 5]) for _ in range(ROWS)], pa.int64()),
        "URLHash": pa.array([rng.choice([2868770270353813622, *range(300)]) for _ in range(ROWS)], pa.int64()),
        **{name: pa.array([rng.randrange(n) for _ in range(ROWS)], pa.int16()) for name, n in small.items()},
        **{name: pa.array([rng.choice(values).encode() for _ in range(ROWS)], pa.binary()) for name, values in text.items()},
    }
    pq.write_table(pa.table(columns), path)


FIXTURES = {"flights": (flights, "flights.csv"), "nyc-taxi": (taxi, "taxi.parquet"), "ticks": (ticks, "ticks.csv"),
            "gharchive": (gharchive, "events.json.gz"), "clickbench": (clickbench, "hits.parquet")}


def write_fixture(preset, directory):
    make, name = FIXTURES[preset]
    make(directory / name, random.Random(40))
    return directory / name
