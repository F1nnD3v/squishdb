#!/usr/bin/env python3
"""Peak RSS and time of `squishdb export` at N rows and 10N rows.

Usage: python3 benchmarks/export_memory.py [ROWS] [BIN ...]

ROWS defaults to 500000. BIN defaults to target/release/squishdb, built with
`cargo build --release --features parquet`. Pass two binaries to compare builds, their runs
are interleaved. Each table has INTEGER, REAL, and TEXT columns at about 155 CSV bytes a row.
"""
import os
import random
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROUNDS = 2
FORMATS = ("csv", "arrow", "parquet")  # TSV uses the CSV writer


def run_measured(cmd: list[str], **popen) -> tuple[int, float, int]:
    """Runs `cmd` and returns (exit code, seconds, peak RSS in bytes)."""
    t0 = time.perf_counter()
    proc = subprocess.Popen(cmd, **popen)
    if os.name == "nt":
        import ctypes
        from ctypes import wintypes

        class Counters(ctypes.Structure):
            _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
                (n, ctypes.c_size_t) for n in ("peak_rss", "b", "c", "d", "e", "f", "g", "h")
            ]

        proc.wait()
        secs = time.perf_counter() - t0
        c = Counters(cb=ctypes.sizeof(Counters))
        # The handle stays readable after exit, and the peak counter survives with it.
        fn = ctypes.windll.kernel32.K32GetProcessMemoryInfo
        fn.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]
        if not fn(int(proc._handle), ctypes.byref(c), c.cb):
            raise ctypes.WinError()
        peak = c.peak_rss
    else:
        _, status, usage = os.wait4(proc.pid, 0)
        secs = time.perf_counter() - t0
        proc.returncode = os.waitstatus_to_exitcode(status)
        peak = usage.ru_maxrss * (1 if sys.platform == "darwin" else 1024)
    return proc.returncode, secs, peak


def run_peak_rss(cmd: list[str]) -> tuple[float, int]:
    """Runs `cmd`, which must succeed, and returns (seconds, peak RSS in bytes)."""
    code, secs, peak = run_measured(cmd, stdout=subprocess.DEVNULL)
    if code:
        raise SystemExit(f"{cmd} exited with {code}")
    return secs, peak


def build_db(binary: str, tmp: Path, rows: int) -> Path:
    rng = random.Random(1)
    csv, db = tmp / f"{rows}.csv", tmp / f"{rows}.sqdb"
    with csv.open("w", newline="") as f:
        f.write("id,px,sym,note,payload\n")
        for i in range(rows):
            h = rng.getrandbits(480)
            note = "" if h % 5 == 0 else f"n{h % 100000}"
            f.write(f"{i},{(h & 0xFFFF) / 7.0!r},s{h % 97},{note},{h:0120x}\n")
    subprocess.run([binary, "import", db, csv, "--table", "t"], check=True, stdout=subprocess.DEVNULL)
    csv.unlink()
    return db


def main() -> None:
    rows = int(sys.argv[1]) if len(sys.argv) > 1 else 500_000
    bins = sys.argv[2:] or [str(Path(__file__).parents[1] / "target/release/squishdb")]
    with tempfile.TemporaryDirectory() as d:
        tmp = Path(d)
        for n in (rows, rows * 10):
            db = build_db(bins[0], tmp, n)
            for fmt in FORMATS:
                runs: dict[str, list[tuple[float, int]]] = {b: [] for b in bins}
                for _ in range(ROUNDS):
                    for b in bins:
                        out = tmp / f"out.{fmt}"
                        runs[b].append(run_peak_rss([b, "export", str(db), "t", str(out)]))
                for b in bins:
                    secs = [s for s, _ in runs[b]]
                    peak = [p for _, p in runs[b]]
                    print(
                        f"{n:>9} rows {fmt:<8} {Path(b).name:<14} peak RSS "
                        f"{statistics.median(peak) / 2**20:7.1f} MiB (max {max(peak) / 2**20:.1f}), "
                        f"{statistics.median(secs):.2f} s ({min(secs):.2f} to {max(secs):.2f}), "
                        f"{out.stat().st_size} bytes",
                        flush=True,
                    )
            db.unlink()


if __name__ == "__main__":
    main()
