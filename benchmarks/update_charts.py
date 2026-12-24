"""
Regenerates docs/charts/storage-comparison.svg, docs/charts/speed-comparison.svg, and the
row order tables in README.md directly from measured benchmark JSON files:
  - benchmarks/v2_results.json
  - benchmarks/industry_results.json
  - benchmarks/throughput_results.json
"""

import json
import math
import os
import re
import subprocess
import sys

from result_check import require_verified

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BENCH_DIR = os.path.join(ROOT, "benchmarks")
CHARTS_DIR = os.path.join(ROOT, "docs", "charts")


def mb(b: int) -> float:
    return b / (1024.0 * 1024.0)


def measure_throughput():
    """Runs release throughput benchmark test and parses measured rows/sec."""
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
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True, check=True)
    out = proc.stdout + "\n" + proc.stderr

    def grab(pattern: str) -> int:
        m = re.search(pattern, out)
        if not m:
            raise RuntimeError(f"Could not find '{pattern}' in cargo test output:\n{out}")
        return int(m.group(1))

    data = {
        "single_row_fsync_rps": grab(r"sync_wal=true, fsync every row\): .* = (\d+) rows/sec"),
        "single_row_buffered_rps": grab(r"sync_wal=false\): .* = (\d+) rows/sec"),
        "batched_1k_fsync_rps": grab(r"Batched WAL tx .* = (\d+) rows/sec"),
        "bulk_pax_checkpoint_rps": grab(r"Bulk PAX-v4 insert .* = (\d+) rows/sec"),
    }
    with open(os.path.join(BENCH_DIR, "throughput_results.json"), "w", encoding="utf-8") as f:
        json.dump(data, f, indent=2)
    return data


def size_ratio(other: int, squish: int) -> str:
    return f"{other/squish:.2f}x smaller" if squish <= other else f"{squish/other:.2f}x larger"


def generate_storage_svg(v2, industry):
    blobs = next(x for x in industry["workloads"] if "Random Blobs" in x["label"])
    pt = v2["point_lookups"]
    blob_overhead_per_row = (blobs["squish_balanced"] - 2000 * 4096) / 2000.0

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
    height = grid_end + 28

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
  <text class="legend" x="440" y="57">SquishDB v0.5 (balanced), original order</text>
  <rect class="bar-parquet" x="184" y="66" width="10" height="10" rx="2" />
  <text class="legend" x="200" y="75">Parquet (Zstd L9), clustered</text>
  <rect class="bar-squish" x="424" y="66" width="10" height="10" rx="2" />
  <text class="legend" x="440" y="75">SquishDB v0.5 (balanced), clustered</text>
{grid}
{rows_svg}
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
        ms = [c[f"{e}_{o}_ms"] for e in ("parquet", "squish") for o in ("original", "clustered")]
        costs.append(f"| {c['label']} | " + " | ".join(f"{m:.0f} ms" for m in ms) + " |")
    return (
        "File sizes in bytes:\n\n" + "\n".join(sizes)
        + "\n\nLoad time, median of three runs:\n\n" + "\n".join(costs)
    )


def update_readme(v2):
    path = os.path.join(ROOT, "README.md")
    with open(path, "r", encoding="utf-8") as f:
        text = f.read()
    start, end = "<!-- row-order-tables:start -->\n", "\n<!-- row-order-tables:end -->"
    head, rest = text.split(start)
    _, tail = rest.split(end)
    with open(path, "w", encoding="utf-8", newline="\n") as f:
        f.write(head + start + row_order_tables(v2) + end + tail)


def generate_speed_svg(v2, tp):
    gb_sq = v2["analytics"]["sqlite_ms"]
    gb_sh = v2["analytics"]["squish_ms"]
    pt_sq = v2["point_lookups"]["sqlite_idx_ms"]
    pt_sh = v2["point_lookups"]["squish_idx_ms"]

    max_ms = max(gb_sq, gb_sh, pt_sq, pt_sh, 25.0)
    axis_max = math.ceil(max_ms / 5.0) * 5.0
    px_per_ms = 420.0 / axis_max

    def wm(ms: float) -> float:
        return round(ms * px_per_ms, 1)

    def xm(ms: float) -> float:
        return round(205.0 + ms * px_per_ms + 6.5, 1)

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

    t1 = round(axis_max * 0.4)
    t2 = round(axis_max * 0.8)
    t3 = round(axis_max)
    x_t1 = round(205.0 + t1 * px_per_ms, 1)
    x_t2 = round(205.0 + t2 * px_per_ms, 1)
    x_t3 = round(205.0 + t3 * px_per_ms, 1)

    def ratio(sqlite_ms: float, squish_ms: float) -> str:
        if sqlite_ms <= 0 or squish_ms <= 0:
            return "n/a"
        if squish_ms > sqlite_ms:
            return f"{squish_ms/sqlite_ms:.2f}x slower"
        return f"{sqlite_ms/squish_ms:.2f}x faster"

    gb_ratio = ratio(gb_sq, gb_sh)
    pt_ratio = ratio(pt_sq, pt_sh)

    svg = f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 760 355" width="760" height="355" role="img" aria-label="Query latency and insert throughput comparison for SquishDB and SQLite">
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

  <rect class="bg" x="0.5" y="0.5" width="759" height="354" rx="10" />

  <!-- Top section: Query latency -->
  <text class="title" x="24" y="34">Query latency (ms, lower is better)</text>
  <rect class="bar-sqlite" x="310" y="24" width="10" height="10" rx="2" />
  <text class="legend" x="326" y="33">SQLite C</text>
  <rect class="bar-squish" x="402" y="24" width="10" height="10" rx="2" />
  <text class="legend" x="418" y="33">SquishDB v0.5</text>

  <line class="grid" x1="205" y1="50" x2="205" y2="148" />
  <line class="grid" x1="{x_t1}" y1="50" x2="{x_t1}" y2="148" />
  <line class="grid" x1="{x_t2}" y1="50" x2="{x_t2}" y2="148" />
  <line class="grid" x1="{x_t3}" y1="50" x2="{x_t3}" y2="148" />

  <text class="axis" x="205" y="162" text-anchor="middle">0 ms</text>
  <text class="axis" x="{x_t1}" y="162" text-anchor="middle">{t1} ms</text>
  <text class="axis" x="{x_t2}" y="162" text-anchor="middle">{t2} ms</text>
  <text class="axis" x="{x_t3}" y="162" text-anchor="middle">{t3} ms</text>

  <!-- GROUP BY -->
  <text class="label" x="24" y="70">GROUP BY + aggregates</text>
  <text class="sub" x="24" y="85">100k rows (parallel)</text>
  <rect class="bar-sqlite" x="205" y="57" width="{wm(gb_sq)}" height="13" rx="2" />
  <text class="val" x="{xm(gb_sq)}" y="68">{gb_sq:.2f} ms</text>
  <rect class="bar-squish" x="205" y="74" width="{wm(gb_sh)}" height="13" rx="2" />
  <text class="val-sq" x="{xm(gb_sh)}" y="85">{gb_sh:.2f} ms ({gb_ratio})</text>

  <!-- UUID lookups -->
  <text class="label" x="24" y="121">200 random UUID lookups</text>
  <text class="sub" x="24" y="136">40k rows, B-tree indexed</text>
  <rect class="bar-sqlite" x="205" y="108" width="{wm(pt_sq)}" height="13" rx="2" />
  <text class="val" x="{xm(pt_sq)}" y="119">{pt_sq:.2f} ms</text>
  <rect class="bar-squish" x="205" y="125" width="{wm(pt_sh)}" height="13" rx="2" />
  <text class="val-sq" x="{xm(pt_sh)}" y="136">{pt_sh:.2f} ms ({pt_ratio})</text>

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
</svg>
"""
    os.makedirs(CHARTS_DIR, exist_ok=True)
    with open(os.path.join(CHARTS_DIR, "speed-comparison.svg"), "w", encoding="utf-8", newline="\n") as f:
        f.write(svg)


def main():
    v2_path = os.path.join(BENCH_DIR, "v2_results.json")
    ind_path = os.path.join(BENCH_DIR, "industry_results.json")
    tp_path = os.path.join(BENCH_DIR, "throughput_results.json")

    with open(v2_path, "r", encoding="utf-8") as f:
        v2 = json.load(f)
    require_verified(v2)
    with open(ind_path, "r", encoding="utf-8") as f:
        industry = json.load(f)

    if "--measure-throughput" in sys.argv or not os.path.exists(tp_path):
        tp = measure_throughput()
    else:
        with open(tp_path, "r", encoding="utf-8") as f:
            tp = json.load(f)

    generate_storage_svg(v2, industry)
    generate_speed_svg(v2, tp)
    update_readme(v2)
    print("Updated docs/charts/storage-comparison.svg, docs/charts/speed-comparison.svg, and README.md")


if __name__ == "__main__":
    main()
