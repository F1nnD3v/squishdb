"""
Regenerates docs/charts/storage-comparison.svg, docs/charts/speed-comparison.svg, and the
README.md text between `<!-- NAME:start -->` and `<!-- NAME:end -->` from measured benchmark JSON files:
  - benchmarks/v2_results.json
  - benchmarks/industry_results.json
  - benchmarks/throughput_results.json

Copies the three reports to docs/benchmarks, so commit them with the charts.

Reports of real_world.py are optional. The script copies those in benchmarks/ too, keeps the published
ones of the other presets, and writes docs/benchmarks/REAL_WORKLOADS.md, docs/charts/real-workloads.svg and
the README block real-table.

    python3 benchmarks/update_charts.py --measure-throughput
    python3 benchmarks/update_charts.py --reports docs/benchmarks   render the published reports again
"""

import argparse
import html
import json
import math
import os
import re
import shutil
import statistics
import subprocess

from latency import PERCENTILES, check_series, require, run_settings
from result_check import require_verified

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BENCH_DIR = os.path.join(ROOT, "benchmarks")
CHARTS_DIR = os.path.join(ROOT, "docs", "charts")
README_PATH = os.path.join(ROOT, "README.md")
PUBLISHED_DIR = os.path.join(ROOT, "docs", "benchmarks")
REPORTS = ("v2_results.json", "industry_results.json", "throughput_results.json")
THROUGHPUT_ROUNDS = 5
REPOSITORY = "https://github.com/F1nnD3v/squishdb"
# The tick preset is missing, because nobody else can repeat a run on a local file.
REAL_PRESETS = ("flights", "nyc-taxi", "gharchive", "clickbench", "tpch")
REAL_ENGINES = {"sqlite": "SQLite", "duckdb": "DuckDB", "parquet": "Parquet (DuckDB)", "squishdb": "SquishDB"}


def mb(b: int) -> float:
    return b / (1024.0 * 1024.0)


def warm(section, engine):
    """Summary of the warm-connection query times in milliseconds."""
    return section["latency"]["engines"][engine]["warm_query_ms"]["summary"]


def measure_throughput(path):
    """Runs the release throughput test several times and reports the median rows/sec of each rate."""
    cmd = [
        "cargo",
        "test",
        "--release",
        "--test",
        "adversarial_bugs",
        "bug_hunt_insert_rate_throughput_limits",
        "--",
        "--nocapture",
    ]
    patterns = {
        "single_row_fsync_rps": r"sync_wal=true, fsync every row\): .* = (\d+) rows/sec",
        "single_row_buffered_rps": r"sync_wal=false\): .* = (\d+) rows/sec",
        "batched_1k_fsync_rps": r"Batched WAL tx .* = (\d+) rows/sec",
        "bulk_pax_checkpoint_rps": r"Bulk PAX-v4 insert .* = (\d+) rows/sec",
    }
    run = run_settings("full")
    samples = {field: [] for field in patterns}
    for _ in range(THROUGHPUT_ROUNDS):
        proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True)
        out = proc.stdout + "\n" + proc.stderr
        for field, pattern in patterns.items():
            m = re.search(pattern, out)
            if not m:
                raise RuntimeError(f"Could not find '{pattern}' in cargo test output:\n{out}")
            samples[field].append(int(m.group(1)))
    data = {"run": run, "samples": samples,
            **{field: statistics.median(values) for field, values in samples.items()}}
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        json.dump(data, f, indent=2)


def load_throughput(path):
    with open(path, "r", encoding="utf-8") as f:
        tp = json.load(f)
    require(tp.get("samples"), f"{path} has no raw samples. Run update_charts.py --measure-throughput.")
    for field, values in tp["samples"].items():
        require(tp[field] == statistics.median(values), f"{path}: {field} is not the median of its samples")
    return tp


def measured_note(*runs) -> str:
    """Names the measured commits and the last release before them, because a release may not have their speed."""
    notes = []
    for commit in sorted({run["commit"] for run in runs}):
        # A checkout without tags has no release to name.
        found = subprocess.run(["git", "describe", "--tags", "--long", "--match", "v*", commit], cwd=ROOT,
                               capture_output=True, text=True).stdout.strip()
        tag, distance, _ = found.rsplit("-", 2) if found else ("", "", "")
        notes.append(f"commit {commit[:7]}" + (f", {'which is' if distance == '0' else 'after'} {tag}" if tag else ""))
    return f"Measured at {' and '.join(notes)}."


def speed_ratio(sqlite_ms: float, squish_ms: float) -> str:
    if squish_ms > sqlite_ms:
        return f"{squish_ms/sqlite_ms:.2f}x slower"
    return f"{sqlite_ms/squish_ms:.2f}x faster"


def random_blobs(industry):
    """The incompressible workload and the bytes per row that SquishDB adds to it."""
    blobs = next(x for x in industry["workloads"] if "Random Blobs" in x["label"])
    return blobs, (blobs["squish_balanced"] - 2000 * 4096) / 2000.0


def size_ratio(other: int, squish: int) -> str:
    return f"{other/squish:.2f}x smaller" if squish <= other else f"{squish/other:.2f}x larger"


def generate_storage_svg(v2, industry):
    blobs, blob_overhead_per_row = random_blobs(industry)
    pt = v2["point_lookups"]

    # Scale: x=195 (0 MB) to x=595 (15 MB) -> 400 / 15 = 26.6667 px/MB
    px_per_mb = 400.0 / 15.0

    # (label, sub-label, [(bar class, bytes, note)])
    groups = []
    for case in v2["clustering"]:
        name = case["label"].split(" (")[0]
        bars = [("sqlite", case["sqlite_bytes"], "")]
        for order, suffix in (("original", "-orig"), ("clustered", "")):
            pq_b, sq_b = case[f"parquet_{order}_bytes"], case[f"squish_{order}_bytes"]
            bars.append((f"parquet{suffix}", pq_b, ""))
            bars.append((f"squish{suffix}", sq_b, f" ({size_ratio(pq_b, sq_b)} than Parquet)"))
        groups.append((name, f"{case['rows'] // 1000}k rows", bars))
    uid_sq, uid_sh = pt["sqlite_with_idx_bytes"], pt["squish_idx_bytes"]
    groups.append(("UUID indexed table", "40k rows + B-tree", [
        ("sqlite", uid_sq, ""),
        ("squish-orig", uid_sh, f" ({size_ratio(uid_sq, uid_sh)} than SQLite)"),
    ]))
    groups.append(("Random 4 KB blobs", "Incompressible", [
        ("sqlite", blobs["sqlite"], ""),
        ("parquet-orig", blobs["parquet_zstd9"], ""),
        ("squish-orig", blobs["squish_balanced"], f" (+{blob_overhead_per_row:.2f} B/row)"),
    ]))

    y = 100
    rows_svg = ""
    for name, sub, bars in groups:
        rows_svg += f"""
  <text class="label" x="24" y="{y + 15}">{name}</text>
  <text class="sub" x="24" y="{y + 30}">{sub}</text>"""
        for cls, size, note in bars:
            width = round(mb(size) * px_per_mb, 1)
            val = "val-sq" if cls.startswith("squish") else "val"
            rows_svg += f"""
  <rect class="bar-{cls}" x="195" y="{y}" width="{width}" height="11" rx="2" />
  <text class="{val}" x="{round(201.5 + width, 1)}" y="{y + 9}">{mb(size):.2f} MB{note}</text>"""
            y += 14
        y += 16
    grid_end = y - 8
    height = grid_end + 48

    grid = ""
    for tick in (0, 5, 10, 15):
        x = round(195 + tick * px_per_mb, 1)
        grid += f"""
  <line class="grid" x1="{x}" y1="92" x2="{x}" y2="{grid_end}" />
  <text class="axis" x="{x}" y="{grid_end + 16}" text-anchor="middle">{tick} MB</text>"""

    svg = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 {height}" width="760" height="{height}" role="img" aria-label="Disk size comparison between SQLite, Parquet, and SquishDB">
  <defs>
    <style>
      .bg {{ fill: #0d1117; stroke: #30363d; stroke-width: 1; }}
      .title {{ font: 600 15px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #e6edf3; }}
      .legend {{ font: 500 12px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #9198a1; }}
      .label {{ font: 500 12px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #c9d1d9; }}
      .sub {{ font: 400 11px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #8b949e; }}
      .val {{ font: 500 11px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #c9d1d9; }}
      .val-sq {{ font: 600 11px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #3fb950; }}
      .axis {{ font: 400 10px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #6e7681; }}
      .grid {{ stroke: #21262d; stroke-width: 1; }}
      .bar-sqlite {{ fill: #6e7681; }}
      .bar-parquet {{ fill: #d29922; }}
      .bar-squish {{ fill: #2ea043; }}
      .bar-parquet-orig {{ fill: #7d5c1b; }}
      .bar-squish-orig {{ fill: #1f6b30; }}
    </style>
  </defs>

  <rect class="bg" x="0.5" y="0.5" width="759" height="{height - 1}" rx="10" />

  <text class="title" x="24" y="34">Disk size on identical rows in the same row order (MB, lower is better)</text>

  <!-- Legend -->
  <rect class="bar-sqlite" x="24" y="48" width="10" height="10" rx="2" />
  <text class="legend" x="40" y="57">SQLite C (vacuumed)</text>
  <rect class="bar-parquet-orig" x="184" y="48" width="10" height="10" rx="2" />
  <text class="legend" x="200" y="57">Parquet (Zstd L9), original order</text>
  <rect class="bar-squish-orig" x="424" y="48" width="10" height="10" rx="2" />
  <text class="legend" x="440" y="57">SquishDB (balanced), original order</text>
  <rect class="bar-parquet" x="184" y="66" width="10" height="10" rx="2" />
  <text class="legend" x="200" y="75">Parquet (Zstd L9), clustered</text>
  <rect class="bar-squish" x="424" y="66" width="10" height="10" rx="2" />
  <text class="legend" x="440" y="75">SquishDB (balanced), clustered</text>
{grid}
{rows_svg}
  <text class="sub" x="24" y="{height - 12}">{measured_note(v2["run"])}</text>
</svg>
"""
    os.makedirs(CHARTS_DIR, exist_ok=True)
    with open(os.path.join(CHARTS_DIR, "storage-comparison.svg"), "w", encoding="utf-8", newline="\n") as f:
        f.write(svg)


def row_order_tables(v2) -> str:
    sizes = [
        "| Dataset | Row order | SQLite C | Parquet (Zstd L9) | SquishDB (balanced) | SquishDB vs SQLite | SquishDB vs Parquet |",
        "|---|---|---:|---:|---:|---:|---:|",
    ]
    costs = [
        "| Dataset | Parquet write | Parquet sort and write | SquishDB load | SquishDB load with clustering |",
        "|---|---:|---:|---:|---:|",
    ]
    for c in v2["clustering"]:
        sq = c["sqlite_bytes"]
        for order in ("original", "clustered"):
            keys = c["cluster_by"].replace(",", ", ")
            order_text = "original" if order == "original" else f"clustered by `{keys}`"
            pq, sh = c[f"parquet_{order}_bytes"], c[f"squish_{order}_bytes"]
            sizes.append(
                f"| {c['label']} | {order_text} | {sq:,} | {pq:,} | {sh:,} "
                f"| {size_ratio(sq, sh)} | {size_ratio(pq, sh)} |"
            )
        ms = [c[f"{e}_{o}_ms"]["summary"]["median"] for e in ("parquet", "squish") for o in ("original", "clustered")]
        costs.append(f"| {c['label']} | " + " | ".join(f"{m:.0f} ms" for m in ms) + " |")
    return (
        "File sizes in bytes:\n\n" + "\n".join(sizes)
        + f"\n\nLoad time, median of {v2['run']['sizes']['load_runs']} runs:\n\n" + "\n".join(costs)
    )


def fmt_ms(ms):
    """Milliseconds with three digits after the point below 1 ms, or n/a for a missing percentile."""
    return "n/a" if ms is None else f"{ms:,.3f} ms" if ms < 1 else f"{ms:,.2f} ms"


def headline_table(v2, industry) -> str:
    pt, olap = v2["point_lookups"], v2["analytics"]
    orders = next(c for c in v2["clustering"] if "E-Commerce" in c["label"])
    blobs, blob_overhead = random_blobs(industry)
    lines = [
        "| Benchmark | SQLite C | Parquet (Zstd L9) | SquishDB | Comparison |",
        "|---|---:|---:|---:|---:|",
    ]
    for name, section, engines, sq, sh in (
        ("GROUP BY + SUM/AVG/COUNT, median (100k rows)", olap, ("sqlite", "squish"),
         orders["sqlite_bytes"], orders["squish_original_bytes"]),
        ("UUID lookup, median (40k rows, B-tree)", pt, ("sqlite_idx", "squish_idx"),
         pt["sqlite_with_idx_bytes"], pt["squish_idx_bytes"]),
    ):
        sq_ms, sh_ms = (warm(section, e)["median"] for e in engines)
        lines.append(f"| {name} | {fmt_ms(sq_ms)}, {mb(sq):.2f} MB | n/a | {fmt_ms(sh_ms)}, {mb(sh):.2f} MB "
                     f"| {speed_ratio(sq_ms, sh_ms)}, {size_ratio(sq, sh)} |")
    sq, sh = pt["sqlite_idx_overhead_bytes"], pt["squish_idx_overhead_bytes"]
    lines.append(f"| UUID B-tree index disk overhead (40k rows) | +{sq / 1024:,.0f} KB | n/a "
                 f"| +{sh / 1024:,.0f} KB | {size_ratio(sq, sh)} B-tree index |")
    lines.append(f"| Random 4 KB blobs (incompressible) | {mb(blobs['sqlite']):.2f} MB | {mb(blobs['parquet_zstd9']):.2f} MB "
                 f"| {mb(blobs['squish_balanced']):.2f} MB | {blob_overhead:+.2f} B/row overhead |")
    return "\n".join(lines)


def machine(run) -> str:
    hw = run["hardware"]
    ram = f", {hw['ram_bytes'] / 2**30:.0f} GiB RAM" if hw["ram_bytes"] else ""
    return f"{hw['cpu']}, {hw['logical_cores']} logical cores{ram}, {run['os']}"


def latency_table(v2) -> str:
    lines = [
        "| Query | Engine | Samples | Median | " + " | ".join(f"p{p}" for p in PERCENTILES)
        + " | Open and first query, new process | Peak process memory |",
        "|---|---|---:|---:|" + "---:|" * len(PERCENTILES) + "---:|---:|",
    ]
    for name, section, engines in (
        ("GROUP BY + SUM/AVG/COUNT (100k rows)", v2["analytics"], ("sqlite", "squish")),
        ("UUID lookup (40k rows, B-tree)", v2["point_lookups"], ("sqlite_idx", "squish_idx")),
    ):
        for label, engine in zip(("SQLite C", "SquishDB"), engines):
            record, s = section["latency"]["engines"][engine], warm(section, engine)
            cells = [name, label, f"{s['n']:,}", fmt_ms(s["median"]), *(fmt_ms(s[f"p{p}"]) for p in PERCENTILES),
                     fmt_ms(record["open_and_first_query_ms"]["summary"]["median"]),
                     f"{mb(record['peak_rss_bytes']['summary']['median']):.1f} MiB"]
            lines.append("| " + " | ".join(cells) + " |")
    return "\n".join(lines) + (
        f"\n\nMeasured on {machine(v2['run'])}. [The raw report](docs/benchmarks/v2_results.json) has every sample."
    )


def throughput_list(tp) -> str:
    return f"""Medians of {len(tp['samples']['single_row_fsync_rps'])} runs in release mode on {machine(tp['run'])}:

- Single-row auto-commit with `sync_wal = true` (fsync per row) measured {tp['single_row_fsync_rps']:,} rows/sec.
- Single-row auto-commit with `sync_wal = false` (buffered WAL) measured {tp['single_row_buffered_rps']:,} rows/sec.
- Batched WAL transaction at 1,000 rows per `COMMIT` with `sync_wal = true` measured {tp['batched_1k_fsync_rps']:,} rows/sec.
- Direct bulk PAX-v4 load plus parallel Brotli checkpoint over 50,000 rows measured {tp['bulk_pax_checkpoint_rps']:,} rows/sec."""


def update_readme(blocks):
    with open(README_PATH, "r", encoding="utf-8") as f:
        text = f.read()
    for name, block in blocks.items():
        start, end = f"<!-- {name}:start -->\n", f"\n<!-- {name}:end -->"
        head, rest = text.split(start)
        _, tail = rest.split(end)
        text = head + start + block + end + tail
    with open(README_PATH, "w", encoding="utf-8", newline="\n") as f:
        f.write(text)


def generate_speed_svg(v2, tp):
    gb_sq, gb_sh = (warm(v2["analytics"], e)["median"] for e in ("sqlite", "squish"))
    pt_sq, pt_sh = (warm(v2["point_lookups"], e)["median"] for e in ("sqlite_idx", "squish_idx"))

    # A lookup takes microseconds and a GROUP BY milliseconds, so each pair has its own scale.
    def wm(ms: float, other: float) -> float:
        return round(ms / max(ms, other) * 300.0, 1)

    def xm(ms: float, other: float) -> float:
        return round(205.0 + wm(ms, other) + 6.5, 1)

    # Log10 scale for throughput: 10^2 to 10^7 across 420 px -> 84 px/decade
    def wt(rps: int) -> float:
        decades = max(0.05, math.log10(max(rps, 100)) - 2.0)
        return round(min(430.0, decades * 84.0), 1)

    def xt(rps: int) -> float:
        return round(205.0 + wt(rps) + 6.5, 1)

    r1 = tp["single_row_fsync_rps"]
    r2 = tp["single_row_buffered_rps"]
    r3 = tp["batched_1k_fsync_rps"]
    r4 = tp["bulk_pax_checkpoint_rps"]

    gb_ratio = speed_ratio(gb_sq, gb_sh)
    pt_ratio = speed_ratio(pt_sq, pt_sh)

    svg = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 375" width="760" height="375" role="img" aria-label="Query latency and insert throughput comparison for SquishDB and SQLite">
  <defs>
    <style>
      .bg {{ fill: #0d1117; stroke: #30363d; stroke-width: 1; }}
      .title {{ font: 600 15px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #e6edf3; }}
      .legend {{ font: 500 12px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #9198a1; }}
      .label {{ font: 500 12px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #c9d1d9; }}
      .sub {{ font: 400 11px system-ui, -apple-system, 'Segoe UI', sans-serif; fill: #8b949e; }}
      .val {{ font: 500 11px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #c9d1d9; }}
      .val-sq {{ font: 600 11px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #3fb950; }}
      .val-blue {{ font: 600 11px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #58a6ff; }}
      .axis {{ font: 400 10px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #6e7681; }}
      .grid {{ stroke: #21262d; stroke-width: 1; }}
      .sep {{ stroke: #30363d; stroke-width: 1; }}
      .bar-sqlite {{ fill: #6e7681; }}
      .bar-squish {{ fill: #2ea043; }}
      .bar-rate {{ fill: #1f6feb; }}
    </style>
  </defs>

  <rect class="bg" x="0.5" y="0.5" width="759" height="374" rx="10" />

  <!-- Top section: Median query latency -->
  <text class="title" x="24" y="34">Median query latency</text>
  <rect class="bar-sqlite" x="310" y="24" width="10" height="10" rx="2" />
  <text class="legend" x="326" y="33">SQLite C</text>
  <rect class="bar-squish" x="402" y="24" width="10" height="10" rx="2" />
  <text class="legend" x="418" y="33">SquishDB</text>

  <line class="grid" x1="205" y1="50" x2="205" y2="148" />
  <text class="axis" x="205" y="162">Warm connection, lower is better. Each pair of bars has its own scale.</text>

  <!-- GROUP BY -->
  <text class="label" x="24" y="70">GROUP BY + aggregates</text>
  <text class="sub" x="24" y="85">100k rows (parallel)</text>
  <rect class="bar-sqlite" x="205" y="57" width="{wm(gb_sq, gb_sh)}" height="13" rx="2" />
  <text class="val" x="{xm(gb_sq, gb_sh)}" y="68">{fmt_ms(gb_sq)}</text>
  <rect class="bar-squish" x="205" y="74" width="{wm(gb_sh, gb_sq)}" height="13" rx="2" />
  <text class="val-sq" x="{xm(gb_sh, gb_sq)}" y="85">{fmt_ms(gb_sh)} ({gb_ratio})</text>

  <!-- UUID lookups -->
  <text class="label" x="24" y="121">Random UUID lookup</text>
  <text class="sub" x="24" y="136">40k rows, B-tree indexed</text>
  <rect class="bar-sqlite" x="205" y="108" width="{wm(pt_sq, pt_sh)}" height="13" rx="2" />
  <text class="val" x="{xm(pt_sq, pt_sh)}" y="119">{fmt_ms(pt_sq)}</text>
  <rect class="bar-squish" x="205" y="125" width="{wm(pt_sh, pt_sq)}" height="13" rx="2" />
  <text class="val-sq" x="{xm(pt_sh, pt_sq)}" y="136">{fmt_ms(pt_sh)} ({pt_ratio})</text>

  <line class="sep" x1="24" y1="178" x2="736" y2="178" />

  <!-- Bottom section: Insert throughput (log10 scale: 10^2 to 10^7 across 420 px -> 84 px/decade) -->
  <text class="title" x="24" y="206">SquishDB insert throughput (rows/sec, log scale, higher is better)</text>

  <line class="grid" x1="205" y1="220" x2="205" y2="326" />
  <line class="grid" x1="289" y1="220" x2="289" y2="326" />
  <line class="grid" x1="373" y1="220" x2="373" y2="326" />
  <line class="grid" x1="457" y1="220" x2="457" y2="326" />
  <line class="grid" x1="541" y1="220" x2="541" y2="326" />
  <line class="grid" x1="625" y1="220" x2="625" y2="326" />

  <text class="axis" x="205" y="342" text-anchor="middle">100</text>
  <text class="axis" x="289" y="342" text-anchor="middle">1k</text>
  <text class="axis" x="373" y="342" text-anchor="middle">10k</text>
  <text class="axis" x="457" y="342" text-anchor="middle">100k</text>
  <text class="axis" x="541" y="342" text-anchor="middle">1M</text>
  <text class="axis" x="625" y="342" text-anchor="middle">10M</text>

  <text class="label" x="24" y="238">Single-row fsync</text>
  <rect class="bar-rate" x="205" y="226" width="{wt(r1)}" height="14" rx="2" />
  <text class="val-blue" x="{xt(r1)}" y="237">{r1:,} rows/s</text>

  <text class="label" x="24" y="264">Single-row buffered</text>
  <rect class="bar-rate" x="205" y="252" width="{wt(r2)}" height="14" rx="2" />
  <text class="val-blue" x="{xt(r2)}" y="263">{r2:,} rows/s</text>

  <text class="label" x="24" y="290">Batched 1k/tx (fsync)</text>
  <rect class="bar-rate" x="205" y="278" width="{wt(r3)}" height="14" rx="2" />
  <text class="val-blue" x="{xt(r3)}" y="289">{r3:,} rows/s</text>

  <text class="label" x="24" y="316">Bulk PAX-v4 + parallel cp</text>
  <rect class="bar-squish" x="205" y="304" width="{wt(r4)}" height="14" rx="2" />
  <text class="val-sq" x="{xt(r4)}" y="315">{r4:,} rows/s</text>
  <text class="sub" x="24" y="363">{measured_note(v2["run"], tp["run"])}</text>
</svg>
"""
    os.makedirs(CHARTS_DIR, exist_ok=True)
    with open(os.path.join(CHARTS_DIR, "speed-comparison.svg"), "w", encoding="utf-8", newline="\n") as f:
        f.write(svg)


def table(header, align, rows):
    lines = ["| " + " | ".join(r) + " |" for r in (header, *rows)]
    return "\n".join([lines[0], align, *lines[1:]])


def real_report_name(preset):
    return f"real_{preset}_results.json"


def load_real_reports(bench_dir):
    """The newest report per preset, from `bench_dir` or else from the published ones."""
    reports = {}
    for preset in REAL_PRESETS:
        path = next((p for p in (os.path.join(d, real_report_name(preset)) for d in (bench_dir, PUBLISHED_DIR))
                     if os.path.exists(p)), None)
        if not path:
            continue
        with open(path, "r", encoding="utf-8") as f:
            r = json.load(f)
        require(r.get("verified") is True and r["checks"], f"{path} is not from a verified run. Run real_world.py again.")
        require(r["run"]["mode"] == "full" and r["dataset"]["data_kind"] != "local",
                f"{path}: only a full run on data that readers can get may be published")
        require(not r["run"]["uncommitted_changes"],
                f"{path}: the run had uncommitted changes, so its commit does not name the code. Commit and rerun.")
        check_series(r, path)
        reports[preset] = path, r
    return reports


def query_median(query, engine):
    record = query.get("latency", {}).get("engines", {}).get(engine)
    return record["warm_query_ms"]["summary"]["median"] if record else None


def count_faster(queries, engine):
    """How often SquishDB beats `engine`, out of the queries that both finished. A timeout or lack of
    memory on one side counts for the other side."""
    faster = compared = 0
    for q in queries:
        ours, theirs = query_median(q, "squishdb"), query_median(q, engine)
        if ours is None and theirs is None:
            continue
        compared += 1
        faster += theirs is None or (ours is not None and ours < theirs)
    return f"{faster} of {compared}"


def generate_real_svg(reports):
    """One row per query of every preset, with the time of SQLite and DuckDB divided by the time of SquishDB."""
    ran = [q for _, r in reports.values() for q in r["queries"] if q["status"]["squishdb"] != "unsupported"]
    ratios = {}
    for q in ran:
        ours = query_median(q, "squishdb")
        times = {e: query_median(q, e) for e in ("sqlite", "duckdb")}
        ratios[id(q)] = {e: t / ours for e, t in times.items() if ours and t}
    values = [v for marks in ratios.values() for v in marks.values()] + [0.1, 10.0]
    low, high = math.log10(min(values) / 1.4), math.log10(max(values) * 1.4)
    plot_width, pitch, top = 222, 14, 150

    def x(plot, ratio):
        return round(plot + (math.log10(ratio) - low) / (high - low) * plot_width, 1)

    ticks = [10.0 ** power for power in range(math.ceil(low), math.floor(high) + 1)]
    # ClickBench has more queries than the other presets together, and short names.
    columns = [(24, 60, [p for p in reports if p == "clickbench"]), (304, 516, [p for p in reports if p != "clickbench"])]
    body, bottoms = [], []
    for left, plot, presets in columns:
        y = top
        rows = []
        for preset in presets:
            r = reports[preset][1]
            row_count = sum(t["rows"] for t in r["dataset"]["tables"])
            rows.append(f'  <text class="head" x="{left}" y="{y + 10}">{preset}, {row_count:,} {r["dataset"]["data_kind"]} rows</text>')
            y += 18
            run = [q for q in r["queries"] if q["status"]["squishdb"] != "unsupported"]
            rows += [f'  <line class="{"own" if ratio == 1 else "grid"}" x1="{x(plot, ratio)}" y1="{y}" '
                     f'x2="{x(plot, ratio)}" y2="{y + pitch * len(run)}" />' for ratio in ticks]
            for q in run:
                marks, mid = ratios[id(q)], y + pitch / 2
                name = html.escape(q["name"])
                times = ", ".join(
                    f"{REAL_ENGINES[e]} {fmt_ms(query_median(q, e)) if query_median(q, e) is not None else q['status'][e]}"
                    for e in ("squishdb", "sqlite", "duckdb"))
                rows.append(f'  <g><title>{preset} {name}: {times}</title>\n'
                            f'  <text class="label" x="{left}" y="{mid + 3.5}">{name}</text>')
                notes = [f"{REAL_ENGINES[e]}: {q['status'][e]}" for e in ("squishdb", "sqlite", "duckdb")
                         if query_median(q, e) is None]
                notes += ["SQLite is faster"] if marks.get("sqlite", 1) < 1 else []
                notes += ["beats DuckDB"] if marks.get("duckdb", 1) > 1 else []
                at = sorted([x(plot, 1), *(x(plot, v) for v in marks.values())])
                rows.append(f'  <line class="link" x1="{at[0]}" y1="{mid}" x2="{at[-1]}" y2="{mid}" />')
                if "sqlite" in marks:
                    rows.append(f'  <circle class="sqlite" cx="{x(plot, marks["sqlite"])}" cy="{mid}" r="4" />')
                if "duckdb" in marks:
                    cx = x(plot, marks["duckdb"])
                    rows.append(f'  <path class="duckdb" d="M{cx} {mid - 5}l5 5l-5 5l-5 -5z" />')
                if notes:
                    # The note goes after the last mark, or further left if the plot ends too soon.
                    # shortcut: a note has room for about 38 characters, use two lines if several engines fail.
                    note = ", ".join(notes)
                    room = plot + plot_width - 5.6 * len(note) - 8
                    start = at[-1] if at[-1] < room else max(plot, min(at[-2:][0], room))
                    rows.append(f'  <text class="note" x="{start + 8:.1f}" y="{mid + 3.5}">{note}</text>')
                rows.append("  </g>")
                y += pitch
            missing = [q["name"] for q in r["queries"] if q not in run]
            if missing:
                rows.append(f'  <text class="note" x="{left}" y="{y + 12}">SquishDB cannot run '
                            f'{len(missing)}: {html.escape(", ".join(missing))}</text>')
                y += pitch
            y += 12
        bottoms.append(y)
        body.append((plot, rows))
    end = max(bottoms)

    out = []
    for plot, rows in body:
        out += [f'  <text class="axis" x="{x(plot, ratio)}" y="{y}" text-anchor="middle">{ratio:,g}x</text>'
                for ratio in ticks for y in (top - 10, end + 6)]
        one = x(plot, 1)
        out.append(f'  <text class="sub" x="{one - 6}" y="{top - 26}" text-anchor="end">faster</text>\n'
                   f'  <text class="sub" x="{one + 6}" y="{top - 26}">slower than SquishDB</text>')
        out += rows
    wins = {e: [int(n) for n in count_faster(ran, e).split(" of ")] for e in ("sqlite", "duckdb")}
    legend = [f"SquishDB is faster on {won} queries, {REAL_ENGINES[e]} on {compared - won}" for e, (won, compared) in wins.items()]
    height = end + 40
    svg = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 {height}" width="760" height="{height}" role="img" aria-label="Times of {len(ran)} queries relative to SquishDB. SQLite: {legend[0]}. DuckDB: {legend[1]}.">
  <defs>
    <style>
      text {{ font-family: system-ui, -apple-system, 'Segoe UI', sans-serif; }}
      .bg {{ fill: #0d1117; stroke: #30363d; stroke-width: 1; }}
      .title {{ font-size: 15px; font-weight: 600; fill: #e6edf3; }}
      .legend {{ font-size: 12px; font-weight: 500; fill: #c9d1d9; }}
      .head {{ font-size: 12px; font-weight: 600; fill: #e6edf3; }}
      .label {{ font-size: 10.5px; fill: #c9d1d9; }}
      .note {{ font-size: 10.5px; font-weight: 600; fill: #e6edf3; stroke: #0d1117; stroke-width: 4px; paint-order: stroke; }}
      .sub {{ font-size: 11px; fill: #8b949e; }}
      .axis {{ font: 400 10px ui-monospace, SFMono-Regular, Menlo, monospace; fill: #8b949e; }}
      .grid {{ stroke: #21262d; stroke-width: 1; }}
      .link {{ stroke: #30363d; stroke-width: 1; }}
      .own {{ stroke: #2ea043; stroke-width: 2; }}
      .sqlite {{ fill: #6e7681; stroke: #0d1117; stroke-width: 1; }}
      .duckdb {{ fill: #a371f7; stroke: #0d1117; stroke-width: 1; }}
    </style>
  </defs>

  <rect class="bg" x="0.5" y="0.5" width="759" height="{height - 1}" rx="10" />
  <text class="title" x="24" y="34">Time of {len(ran)} queries relative to SquishDB (log scale)</text>
  <circle class="sqlite" cx="30" cy="53" r="5" />
  <text class="legend" x="44" y="57">SQLite. {legend[0]}.</text>
  <path class="duckdb" d="M30 65l6 6l-6 6l-6 -6z" />
  <text class="legend" x="44" y="75">DuckDB. {legend[1]}.</text>
  <line class="own" x1="30" y1="82" x2="30" y2="96" />
  <text class="legend" x="44" y="93">SquishDB. A mark left of the line is a faster engine, a mark right of it a slower one.</text>
{chr(10).join(out)}
  <text class="sub" x="24" y="{height - 12}">Medians on a warm connection. {measured_note(*(r["run"] for _, r in reports.values()))}</text>
</svg>
"""
    with open(os.path.join(CHARTS_DIR, "real-workloads.svg"), "w", encoding="utf-8", newline="\n") as f:
        f.write(svg)


def real_table(reports):
    rows = []
    for preset, (_, r) in reports.items():
        sizes, run = r["sizes_bytes"], r["run"]
        unsupported = sum(q["status"]["squishdb"] == "unsupported" for q in r["queries"])
        rows.append([
            f"[{preset}](docs/benchmarks/REAL_WORKLOADS.md#{preset})", r["dataset"]["data_kind"],
            f"{sum(t['rows'] for t in r['dataset']['tables']):,}",
            *(f"{mb(sizes[e]):,.2f} MB" for e in REAL_ENGINES),
            *(count_faster(r["queries"], e) for e in ("sqlite", "duckdb", "parquet")), str(unsupported),
            f"[{run['commit'][:7]}]({REPOSITORY}/tree/{run['commit']}), "
            f"[raw](docs/benchmarks/{real_report_name(preset)})"])
    if not rows:
        return ""
    return table(["Preset", "Data", "Rows", *REAL_ENGINES.values(), "Faster than SQLite", "Faster than DuckDB",
                  "Faster than Parquet (DuckDB)", "Unsupported queries", "Code and raw output"],
                 "|---|---|" + "---:|" * 9 + "---|", rows)


def real_page(reports):
    """Every query of every published report, with the ones that SquishDB loses or cannot run."""
    out = ["# Real workloads", "",
           "`benchmarks/update_charts.py` writes this page from the raw reports in this directory. Do not edit it.",
           "[BENCHMARKS.md](../BENCHMARKS.md#real-workloads) explains the runs. Times are medians on a warm connection, "
           "in milliseconds. The fastest engine of each query is bold. Parquet files have no engine of their own, "
           "so DuckDB queries them.", ""]
    for preset, (_, r) in reports.items():
        data, run, hw = r["dataset"], r["run"], r["run"]["hardware"]
        cell = lambda text: str(text).replace("|", "\\|").replace("\n", " ")
        out += [f"## {preset}", "", f"{data['dataset']}. {data['data_kind'].capitalize()} data. {data['selection']}", ""]
        out += [data["disclaimer"], ""] if data.get("disclaimer") else []
        out += ["```bash", run["command"], "```", "",
                f"- Code: [{run['commit']}]({REPOSITORY}/tree/{run['commit']}). Raw output: "
                f"[{real_report_name(preset)}]({real_report_name(preset)}).",
                f"- Machine: {hw['cpu']}, {hw['logical_cores']} logical cores, {run['os']}, {run['started_utc']}.",
                f"- Licence: {data['licence']}", f"- Schema: {data['schema_mapping']}"]
        out += [f"- Source: {s['url']}, published {s['published']}, downloaded {s['downloaded']}, {s['bytes']:,} bytes, "
                f"SHA-256 `{s['sha256']}`." for s in data.get("sources", [])]
        sizes, load = r["sizes_bytes"], r["load"]
        rows = []
        for engine, label in REAL_ENGINES.items():
            peak = load[engine].get("peak_rss_bytes")
            rows.append([label, f"{sizes[engine]:,}", "" if engine == "squishdb" else
                         size_ratio(sizes[engine], sizes["squishdb"]),
                         f"{load[engine]['load_ms']['summary']['median'] / 1000:,.2f} s",
                         f"{mb(peak['summary']['median']):,.0f} MiB" if peak else "n/a"])
        out += ["", table(["Storage", "Bytes", "SquishDB is", "Load, median", "Load, peak memory"],
                          "|---|---:|---:|---:|---:|", rows), ""]
        rows, missing = [], []
        for q in r["queries"]:
            if q["status"]["squishdb"] == "unsupported":
                missing.append([q["name"], q["missing"], f"`{cell(q['error'])}`"])
                continue
            times = {e: query_median(q, e) for e in REAL_ENGINES}
            best = min(t for t in times.values() if t is not None)
            peak = q["latency"]["engines"].get("squishdb")
            rows.append([cell(q["name"]), q["kind"], *(
                f"timeout after {q['timeout_s']:g} s" if q["status"][e] == "timeout" else q["status"][e] if t is None else f"**{t:,.2f}**" if t == best else f"{t:,.2f}"
                for e, t in times.items()), f"{mb(peak['peak_rss_bytes']['summary']['max']):,.0f} MiB" if peak else "n/a"])
        out += [f"{run['sizes']['rounds'] * run['sizes']['samples']} samples per query and engine.", "",
                table(["Query", "Kind", *REAL_ENGINES.values(), "SquishDB peak memory"],
                      "|---|---|" + "---:|" * 5, rows), ""]
        if missing:
            out += ["SquishDB cannot run these queries, so no engine was timed on them:", "",
                    table(["Query", "Missing in SquishDB", "Error"], "|---|---|---|", missing), ""]
    return "\n".join(out)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--reports", default=BENCH_DIR, help="directory that holds the reports")
    parser.add_argument("--measure-throughput", action="store_true",
                        help="run the insert throughput test first, also done if its report is missing")
    args = parser.parse_args(argv)
    v2_path, ind_path, tp_path = (os.path.join(args.reports, name) for name in REPORTS)

    with open(v2_path, "r", encoding="utf-8") as f:
        v2 = json.load(f)
    require_verified(v2)
    with open(ind_path, "r", encoding="utf-8") as f:
        industry = json.load(f)

    if args.measure_throughput or not os.path.exists(tp_path):
        measure_throughput(tp_path)
    tp = load_throughput(tp_path)
    real = load_real_reports(args.reports)

    generate_storage_svg(v2, industry)
    generate_speed_svg(v2, tp)
    if real:
        generate_real_svg(real)
    update_readme({
        "headline-table": headline_table(v2, industry),
        "row-order-tables": row_order_tables(v2),
        "latency-table": latency_table(v2),
        "throughput-list": throughput_list(tp),
        "real-table": real_table(real),
    })
    os.makedirs(PUBLISHED_DIR, exist_ok=True)
    if real:
        with open(os.path.join(PUBLISHED_DIR, "REAL_WORKLOADS.md"), "w", encoding="utf-8", newline="\n") as f:
            f.write(real_page(real))
    if os.path.abspath(args.reports) != PUBLISHED_DIR:
        for path in (*(os.path.join(args.reports, name) for name in REPORTS), *(path for path, _ in real.values())):
            if os.path.dirname(os.path.abspath(path)) != PUBLISHED_DIR:
                shutil.copyfile(path, os.path.join(PUBLISHED_DIR, os.path.basename(path)))
        print(f"Copied the raw reports to {PUBLISHED_DIR}")
    print("Updated docs/charts and README.md")


if __name__ == "__main__":
    main()
