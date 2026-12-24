"""
Compares the savings that `squishdb analyze --advise` predicts with real rewrites.

For each dataset the script imports the rows without a key, asks for a plan, and applies every
key in the plan to its own copy of the file with ALTER TABLE ... CLUSTER BY and VACUUM. It
prints Markdown tables with the prediction, the measured saving and the difference in points.
It also checks that planning left the database file unchanged.
"""

import hashlib
import json
import os
import random
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor

from bench_v2 import gen_multidevice_iot
from compare_sqlite import (
    COL_INT,
    COL_REAL,
    COL_TEXT,
    SQUISH_BIN,
    gen_app_logs,
    gen_ecommerce,
    pack_stream,
)


def require(ok, message):
    if not ok:
        raise SystemExit(message)


SEEDS = range(5)
SAMPLE = int(os.environ.get("SAMPLE_PAGES", 24))
# Datasets that run at the same time.
PARALLEL = 3


def sensors(n, device, step=lambda rng: 5):
    """Drifting readings. `device(rng, i)` names the sensor of row i."""
    rng = random.Random(11)
    cols = [("seq", COL_INT, True, True), ("ts", COL_INT, False, True),
            ("device", COL_TEXT, False, True), ("temp", COL_REAL, False, True),
            ("volts", COL_INT, False, True)]
    temp, volts, ts, rows = {}, {}, 1_720_000_000, []
    for i in range(1, n + 1):
        ts += step(rng)
        d = device(rng, i)
        temp[d] = round(temp.get(d, rng.uniform(-5, 38)) + rng.uniform(-0.08, 0.08), 2)
        volts.setdefault(d, rng.randint(3550, 4150))
        rows.append((i, ts, f"sensor-{d:05}", temp[d], volts[d]))
    return cols, rows


def already_sorted():
    cols, rows = sensors(150_000, lambda rng, i: i * 50 // 150_001)
    return cols, rows


def random_ids():
    rng = random.Random(12)
    cols = [("id", COL_INT, True, True), ("token", COL_TEXT, False, True),
            ("owner", COL_INT, False, True), ("score", COL_REAL, False, True)]
    return cols, [(i, f"{rng.getrandbits(128):032x}", rng.getrandbits(62), rng.random())
                  for i in range(1, 100_001)]


def skewed():
    """One sensor sends about half of the rows, the next one a quarter, and so on."""
    return sensors(150_000, lambda rng, i: min(int(rng.expovariate(0.7)), 200),
                   lambda rng: rng.randint(1, 9))


def changing():
    """The first 60% of the rows come from one sensor, the rest from 300 interleaved ones."""
    return sensors(250_000, lambda rng, i: 0 if i < 150_000 else i * 7919 % 300)


def many_devices():
    """Sorted, a page of one sample set holds 333 sensors and a page of the whole table 33."""
    return sensors(1_000_000, lambda rng, i: i * 7919 % 2000)


CASES = {
    "Interleaved sensors": gen_multidevice_iot,
    "Same, two indexes": gen_multidevice_iot,
    "JSON logs": gen_app_logs,
    "Orders": gen_ecommerce,
    "Already sorted sensors": already_sorted,
    "Random identifiers": random_ids,
    "Skewed sensors": skewed,
    "Changing distribution": changing,
    "2,000 interleaved sensors": many_devices,
}
INDEXES = {
    "Same, two indexes": "CREATE INDEX t_device ON t (device_id); CREATE INDEX t_ts ON t (ts_sec);",
}


def digest(path):
    with open(path, "rb") as f:
        return hashlib.sha256(f.read()).hexdigest()


def run_case(label):
    cols, rows = CASES[label]()
    with tempfile.TemporaryDirectory(prefix="sq_advice_", ignore_cleanup_errors=True) as tmp:
        source = os.path.join(tmp, "source.sqdb")
        subprocess.run([SQUISH_BIN, "import-bin", source, "balanced"],
                       input=pack_stream("t", cols, rows), check=True, stdout=subprocess.DEVNULL)
        if label in INDEXES:
            subprocess.run([SQUISH_BIN, source, "-c", INDEXES[label]], check=True,
                           stdout=subprocess.DEVNULL)
        n = len(rows)
        del rows
        before = digest(source)

        def plan(seed):
            out = subprocess.run([SQUISH_BIN, "analyze", source, "--advise", "--json",
                                  "--seed", str(seed), "--sample", str(SAMPLE)], check=True, capture_output=True).stdout
            return json.loads(out)["tables"][0]["cluster_plan"]

        plans = [plan(seed) for seed in SEEDS]
        require({**plans[0], "planning_ms": 0} == {**plan(SEEDS[0]), "planning_ms": 0},
                f"{label}: the same seed gave another plan")
        require(digest(source) == before, f"{label}: planning changed the database")

        actual = {}

        def bytes_after(layout):
            key = tuple(layout["key"])
            if layout["kind"] == "current_order":
                return os.path.getsize(source)
            if key not in actual:
                copy = os.path.join(tmp, "copy.sqdb")
                shutil.copyfile(source, copy)
                alter = f"ALTER TABLE t CLUSTER BY ({', '.join(key)}); " if key else ""
                subprocess.run([SQUISH_BIN, copy, "-c", alter + "VACUUM;"], check=True,
                               stdout=subprocess.DEVNULL)
                actual[key] = os.path.getsize(copy)
            return actual[key]

        for p in plans:
            base = bytes_after(p["layouts"][p["baseline"]])
            for layout in p["layouts"]:
                layout["actual_bytes"] = bytes_after(layout)
                layout["actual_saving"] = 1 - layout["actual_bytes"] / base
        return label, n, plans


def main():
    labels = sys.argv[1:] or list(CASES)
    with ThreadPoolExecutor(PARALLEL) as pool:
        results = list(pool.map(run_case, labels))

    pct = lambda x: f"{100 * x:.1f}%"
    key = lambda l: "current order" if l["kind"] == "current_order" else \
        f"`{', '.join(l['key'])}`" if l["key"] else "rowid order"
    print("### Decisions\n\n| Data | Rows | Decision | Best key | Predicted (range) | Measured |"
          " Decisions with 5 seeds | Planning |\n|---|---|---|---|---|---|---|---|")
    for label, n, plans in results:
        p = plans[0]
        pick = p["layouts"][p["selected"]]
        s = pick["saving"]
        votes = [q["decision"] + " " + key(q["layouts"][q["selected"]]) for q in plans]
        votes = ", ".join(f"{votes.count(v)} {v}" for v in dict.fromkeys(votes))
        ms = sorted(q["planning_ms"] for q in plans)
        print(f"| {label} | {n:,} | {p['decision']} | {key(pick)} | {pct(s['estimate'])} "
              f"({pct(s['low'])} to {pct(s['high'])}) | {pct(pick['actual_saving'])} | {votes} "
              f"| {ms[len(ms) // 2]} ms ({ms[0]} to {ms[-1]}) |")
    print("\n### Every measured order, seed 0\n\n| Data | Order | Predicted bytes | Real file bytes |"
          " Predicted saving (range) | Measured saving | Error | In range |\n|---|---|---|---|---|---|---|---|")
    inside = total = 0
    # A key that repeats the current order always measures 0, so it says nothing about the range.
    changed = 0.001
    for label, _, plans in results:
        for i, p in enumerate(plans):
            for l in p["layouts"]:
                s = l["saving"]
                if not s:
                    continue
                hit = s["low"] <= l["actual_saving"] <= s["high"]
                if abs(l["actual_saving"]) >= changed:
                    inside, total = inside + hit, total + 1
                if i == 0:
                    error = 100 * (s["estimate"] - l["actual_saving"])
                    print(f"| {label} | {key(l)} | {l['total_bytes']:,} | {l['actual_bytes']:,} "
                          f"| {pct(s['estimate'])} ({pct(s['low'])} to {pct(s['high'])}) "
                          f"| {pct(l['actual_saving'])} | {error:+.1f} | {'yes' if hit else 'no'} |")
    print(f"\nOrders that change the file by 0.1% or more, over all seeds: the measured saving is "
          f"inside the range for {inside} of {total}.")


if __name__ == "__main__":
    main()
