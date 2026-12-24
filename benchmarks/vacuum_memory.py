#!/usr/bin/env python3
"""Peak RSS, temporary bytes, and elapsed time of VACUUM on a clustered and an unclustered table.

Usage: python3 benchmarks/vacuum_memory.py [--rows N] [--memory-limit MB] [--binary PATH]

--memory-limit runs VACUUM in a memory cgroup (v1 or v2) of that size, so the decoded rows
can exceed the memory the process may use. It needs Linux, root, and a writable cgroup.
"""
import argparse
import os
import random
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CGROUP = Path("/sys/fs/cgroup")
CGROUP_V1 = CGROUP / "memory"


def write_csv(path, rows):
    rng = random.Random(26)
    with open(path, "w") as f:
        f.write("ts,device,status,value,message\n")
        for i in range(rows):
            f.write(
                f"{1700000000 + i},dev-{rng.randrange(5000):04d},{rng.randrange(5)},"
                f"{rng.random() * 100:.3f},request {rng.getrandbits(48):012x} finished\n"
            )


def limited_cgroup(name, megabytes):
    v1 = CGROUP_V1.is_dir()
    group = (CGROUP_V1 if v1 else CGROUP) / name
    group.mkdir()
    (group / ("memory.limit_in_bytes" if v1 else "memory.max")).write_text(str(megabytes << 20))
    return group


def run_vacuum(binary, db, sql, group):
    def join_group():
        if group:
            (group / "cgroup.procs").write_text(str(os.getpid()))

    start = time.monotonic()
    proc = subprocess.Popen(
        [str(binary), str(db), "-c", sql], stdout=subprocess.DEVNULL, preexec_fn=join_group
    )
    temp = {"sort": 0, "total": 0}
    while True:
        pid, status, usage = os.wait4(proc.pid, os.WNOHANG)
        if pid:
            break
        sizes = {"sort": 0, "total": 0}
        for f in db.parent.glob(db.name + ".vacuum*"):
            try:
                size = f.stat().st_size
            except FileNotFoundError:
                continue
            sizes["total"] += size
            sizes["sort"] += size if ".vacuum-sort-" in f.name else 0
        for key in temp:
            temp[key] = max(temp[key], sizes[key])
        time.sleep(0.01)
    proc.returncode = os.waitstatus_to_exitcode(status)
    return proc.returncode, usage.ru_maxrss / 1024, temp, time.monotonic() - start


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawTextHelpFormatter)
    p.add_argument("--rows", type=int, default=3_000_000)
    p.add_argument("--memory-limit", type=int, metavar="MB")
    p.add_argument("--binary", type=Path, action="append", help="repeat to compare builds")
    args = p.parse_args()
    binaries = args.binary or [ROOT / "target" / "release" / "squishdb"]

    with tempfile.TemporaryDirectory(prefix="squishdb_vacuum_") as tmp:
        tmp = Path(tmp)
        csv, source = tmp / "rows.csv", tmp / "source.sqdb"
        write_csv(csv, args.rows)
        subprocess.run([binaries[0], "import", source, csv, "--table", "t"], check=True)
        subprocess.run(
            [binaries[0], source, "-c", "CREATE INDEX t_msg ON t (message);"],
            check=True, stdout=subprocess.DEVNULL,
        )
        print(f"{args.rows:,} rows, CSV {csv.stat().st_size / 1e6:.0f} MB, "
              f"database {source.stat().st_size / 1e6:.0f} MB, "
              f"memory limit {args.memory_limit or 'none'}")
        csv.unlink()
        for binary in binaries:
            for name, sql in [("unclustered", "VACUUM;"), ("clustered", "VACUUM t SORT BY device, ts;")]:
                db = tmp / "run.sqdb"
                shutil.copyfile(source, db)
                group = None
                if args.memory_limit:
                    group = limited_cgroup(f"squishdb-vacuum-{os.getpid()}", args.memory_limit)
                try:
                    code, rss, temp, seconds = run_vacuum(binary, db, sql, group)
                finally:
                    if group:
                        group.rmdir()
                result = "ok" if code == 0 else f"exit {code}"
                print(f"{binary.name} {name}: {result}, peak RSS {rss:.0f} MiB, "
                      f"sort files {temp['sort'] / 1e6:.0f} MB, "
                      f"all temporary files {temp['total'] / 1e6:.0f} MB, {seconds:.1f} s")
                for f in tmp.glob("run.sqdb*"):
                    f.unlink()


if __name__ == "__main__":
    main()
