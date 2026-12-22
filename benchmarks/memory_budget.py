#!/usr/bin/env python3
"""Peak RSS, time and temporary disk space of import, export, VACUUM, GROUP BY, joins and sorts.

Usage: python3 benchmarks/memory_budget.py [--gib N] [--limit SIZE] [--dir DIR] [--out FILE]

N is the size of the CSV source of each table in GiB, 0.05 by default. The target is a process of
at most 512 MiB. Queries and VACUUM run with `SET memory_limit = '256MB'`, because the limit counts
the estimated heap and not the whole process. Import and export run with the default settings of
the command line. docs/MEMORY.md describes the report, and what the 10 GiB run needs.
"""
import argparse
import hashlib
import json
import os
import platform
import random
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from datetime import datetime, timezone
from pathlib import Path

from export_memory import run_measured

ROOT = Path(__file__).resolve().parent.parent
TARGET = 512 << 20
# Free space needed per source byte: the CSV source, its exported copy, the database, and the
# sorted runs and the new file of VACUUM. 1 GiB needed 1.33. The rest is room for a merge with more
# passes, which can hold the runs twice.
DISK_FACTOR = 3.0
# Up to this size every query also runs without a limit, and both outputs must be the same.
# Such a query can take 16 times the source size in memory.
COMPARE_BYTES = 100 << 20
KEYS = 1000
SHAPES = ("narrow", "wide")

QUERIES = {
    "group_by": "SELECT k, COUNT(*), MIN(v), MAX(v) FROM t GROUP BY k ORDER BY k",
    "group_by_many_groups": "SELECT ts, COUNT(*) FROM t GROUP BY ts ORDER BY ts LIMIT 5",
    "group_by_distinct": "SELECT k, COUNT(DISTINCT v) FROM t GROUP BY k ORDER BY k",
    "join": "SELECT d.name, COUNT(*) FROM t JOIN d ON t.k = d.k GROUP BY d.name ORDER BY d.name",
    "sort": "SELECT ts, v FROM t ORDER BY v DESC, ts LIMIT 5",
    "range_scan": "SELECT * FROM t WHERE ts >= 1700000100000 AND ts < 1700000200000",
    "collect_all_rows": "SELECT * FROM t",
}


def generate(shape: str, target_bytes: int, path: str) -> None:
    """Writes rows until the file has `target_bytes`, and prints rows, bytes and SHA-256 as JSON.
    Holds one block of rows. `squishdb export` writes the same bytes back."""
    rng = random.Random(1)
    words = " ".join(rng.choice(("pump", "valve", "alarm", "reset", "open", "closed", "low", "high"))
                     + str(rng.randrange(1000)) for _ in range(20_000))
    digest, size, rows = hashlib.sha256(), 0, 0
    header = "ts,k,v,note\n" if shape == "wide" else "ts,k,v\n"
    with open(path, "wb") as f:
        block = [header]
        while True:
            data = "".join(block).encode()
            f.write(data)
            digest.update(data)
            size += len(data)
            if size >= target_bytes:
                break
            block = []
            for i in range(rows, rows + (500 if shape == "wide" else 50_000)):
                line = f"{1_700_000_000_000 + i * 1000},{i * 7919 % KEYS},{rng.getrandbits(20)}.5"
                if shape == "wide":
                    # 100 bytes to 64 KiB, about 9 KiB on average.
                    at = rng.randrange(60_000)
                    line += f",{i} {words[at:at + int(100 * 640 ** rng.random())].strip()}"
                block.append(line + "\n")
            rows += len(block)
    print(json.dumps({"rows": rows, "source_bytes": size, "sha256": digest.hexdigest()}))


def command_output(*cmd: str) -> str | None:
    try:
        return subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def run_settings(gib: float) -> dict:
    """What a reader needs to repeat the run."""
    status = command_output("git", "status", "--porcelain", "--untracked-files=no")
    return {
        "gib_per_table": gib,
        "started_utc": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "commit": command_output("git", "rev-parse", "HEAD"),
        "uncommitted_changes": None if status is None else bool(status),
        "machine": platform.machine(),
        "logical_cores": os.cpu_count(),
        "os": platform.platform(),
        "rustc": command_output("rustc", "--version"),
    }


def file_sha256(path: Path) -> str:
    with open(path, "rb") as f:
        digest = hashlib.sha256()
        while block := f.read(1 << 20):
            digest.update(block)
    return digest.hexdigest()


def dir_bytes(path: Path) -> int:
    total = 0
    for folder, _, names in os.walk(path):
        for name in names:
            try:
                total += os.stat(os.path.join(folder, name)).st_size
            except OSError:
                pass  # deleted since the listing
    return total


class Runner:
    def __init__(self, binary: str, work: Path, limit: str):
        self.binary, self.work, self.limit = binary, work, limit

    def sql(self, db: Path, text: str) -> str:
        return subprocess.run([self.binary, db, "-c", text], check=True, capture_output=True, text=True).stdout

    def run(self, name: str, args: list, rows: int, limit: str | None = None) -> dict:
        """One operation in its own process. The output goes to a hash, not to memory or disk."""
        before, peak, stop = dir_bytes(self.work), [0], threading.Event()

        def watch() -> None:
            while not stop.wait(0.05):
                peak[0] = max(peak[0], dir_bytes(self.work))

        read_end, write_end = os.pipe()
        digest = hashlib.sha256()

        def drain() -> None:
            with os.fdopen(read_end, "rb") as f:
                while block := f.read(1 << 20):
                    digest.update(block)

        threads = [threading.Thread(target=watch), threading.Thread(target=drain)]
        for t in threads:
            t.start()
        with tempfile.TemporaryFile() as err:
            try:
                code, secs, rss = run_measured([self.binary, *map(str, args)], stdout=write_end, stderr=err)
            finally:
                os.close(write_end)
                stop.set()
                for t in threads:
                    t.join()
            err.seek(0)
            message = err.read().decode(errors="replace").strip()
        if code and "Memory limit exceeded" not in message:
            raise SystemExit(f"{name} exited with {code}: {message}")
        after = dir_bytes(self.work)
        high = max(peak[0], before, after)
        res = {
            "operation": name,
            "status": "memory_limit_error" if code else "complete",
            "error": message or None,
            "memory_limit": limit,
            "elapsed_s": round(secs, 3),
            "peak_rss_bytes": rss,
            "meets_target": code == 0 and rss <= TARGET,
            "rows_processed": None if code else rows,
            "extra_disk_bytes": high - before,
            "temporary_disk_bytes": high - max(before, after),
            "output_sha256": digest.hexdigest(),
        }
        print(f"  {name:<22}{rss / 2**20:8.1f} MiB {secs:9.2f} s  temporary "
              f"{res['temporary_disk_bytes'] / 2**20:8.1f} MiB  {res['status']}", flush=True)
        return res

    def query(self, name: str, db: Path, text: str, rows: int, compare: bool) -> list[dict]:
        limited = self.run(name, [db, "-c", f"SET memory_limit = '{self.limit}'; {text}"], rows, self.limit)
        if not compare:
            return [limited]
        # The same message count in both runs, so the outputs differ only in the rows.
        free = self.run(name + "_no_limit", [db, "-c", f"SET memory_limit = 0; {text}"], rows)
        if limited["status"] == "complete":
            limited["same_as_no_limit"] = self.rows_of(db, self.limit, text) == self.rows_of(db, "0", text)
            if not limited["same_as_no_limit"]:
                raise SystemExit(f"{name}: the output differs from the run without a limit")
        return [limited, free]

    def rows_of(self, db: Path, limit: str, text: str) -> str:
        return self.sql(db, f"SET memory_limit = '{limit}'; {text}").split("\n", 1)[1]


def measure(shape: str, target_bytes: int, runner: Runner) -> dict:
    work = runner.work
    csv, db, copy = work / "source.csv", work / "t.sqdb", work / "copy.csv"
    print(f"{shape}:", flush=True)
    out = subprocess.run([sys.executable, __file__, "generate", shape, str(target_bytes), str(csv)],
                         check=True, capture_output=True, text=True).stdout
    source = json.loads(out)
    rows = source["rows"]
    compare = target_bytes <= COMPARE_BYTES

    ops = [runner.run("import_csv", ["import", db, csv, "--table", "t"], rows)]
    csv.unlink()  # the export has to give these bytes back
    source["database_bytes"] = db.stat().st_size
    ops.append(runner.run("export_csv", ["export", db, "t", copy], rows))
    if file_sha256(copy) != source["sha256"]:
        raise SystemExit(f"{shape}: the exported CSV differs from the source")
    copy.unlink()
    ops.append(runner.run("export_bin", ["export-bin", db, "t"], rows))

    keys = ",".join(f"({k},'key{k:04}')" for k in range(KEYS))
    runner.sql(db, f"CREATE TABLE d (k INTEGER, name TEXT); INSERT INTO d VALUES {keys}; CHECKPOINT;")
    for name, text in QUERIES.items():
        ops += runner.query(name, db, text, rows, compare)
    ops += runner.query("create_index", db, "CREATE INDEX t_v ON t (v); DROP INDEX t_v;", rows, False)

    check = QUERIES["group_by"]
    before = runner.rows_of(db, "0", check)
    runner.sql(db, "ALTER TABLE t CLUSTER BY (k, ts);")
    ops.append(runner.run("vacuum_clustered", [db, "-c", f"SET memory_limit = '{runner.limit}'; VACUUM;"],
                          rows, runner.limit))
    if runner.rows_of(db, "0", check) != before:
        raise SystemExit(f"{shape}: VACUUM changed the rows")
    workers = int(runner.sql(db, "PRAGMA threads").split("\n")[2])
    return {"shape": shape, **source, "worker_count": workers, "compared_without_limit": compare,
            "operations": ops}


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--gib", type=float, default=0.05)
    p.add_argument("--limit", default="256MB")
    p.add_argument("--dir", help="folder for the temporary files, on a disk with enough free space")
    p.add_argument("--out", default=str(Path(__file__).with_name("memory_results.json")))
    p.add_argument("--bin", default=str(ROOT / "target" / "release" / "squishdb"))
    args = p.parse_args()

    target_bytes = int(args.gib * 2**30)
    started = time.perf_counter()
    report = {"run": run_settings(args.gib), "target_rss_bytes": TARGET, "tables": []}
    for shape in SHAPES:
        with tempfile.TemporaryDirectory(dir=args.dir, prefix="squishdb-memory-") as d:
            need, free = target_bytes * DISK_FACTOR, shutil.disk_usage(d).free
            if free < need:
                raise SystemExit(f"{d} has {free / 2**30:.1f} GiB free, this run needs {need / 2**30:.1f} GiB")
            report["tables"].append(measure(shape, target_bytes, Runner(args.bin, Path(d), args.limit)))
    report["elapsed_s"] = round(time.perf_counter() - started, 1)
    Path(args.out).write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    groups = {f"Within {TARGET >> 20} MiB": [], f"Above {TARGET >> 20} MiB": [], "Stopped by the memory limit": []}
    within, above, stopped = groups.values()
    for t in report["tables"]:
        for o in t["operations"]:
            done = o["status"] == "complete"
            (within if o["meets_target"] else above if done else stopped).append(f"{t['shape']}/{o['operation']}")
    for title, names in groups.items():
        print(f"{title}: {', '.join(names) or 'none'}")
    print(f"{report['elapsed_s']} s, report in {args.out}")


if __name__ == "__main__":
    if sys.argv[1:2] == ["generate"]:
        generate(sys.argv[2], int(sys.argv[3]), sys.argv[4])
    else:
        main()
