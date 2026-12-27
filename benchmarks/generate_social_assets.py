"""
Generates publication-ready PNG visual assets for SquishDB:
  - docs/assets/social-preview.png (1280x640 Open Graph / GitHub Social Preview)
  - docs/assets/storage-comparison.png (2x retina render of docs/charts/storage-comparison.svg)
  - docs/assets/speed-comparison.png (2x retina render of docs/charts/speed-comparison.svg)
  - docs/assets/real-workloads.png (2x retina render of docs/charts/real-workloads.svg)

All numbers on social-preview.png are read directly from measured benchmark JSON files:
  - benchmarks/v2_results.json
  - benchmarks/industry_results.json
  - benchmarks/throughput_results.json
"""

import argparse
import html
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET

from result_check import require_verified
from update_charts import load_throughput, measured_note, warm

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BENCH_DIR = os.path.join(ROOT, "benchmarks")
CHARTS_DIR = os.path.join(ROOT, "docs", "charts")
ASSETS_DIR = os.path.join(ROOT, "docs", "assets")

REQUIRED_JSONS = (
    "v2_results.json",
    "industry_results.json",
    "throughput_results.json",
)


def mb(byte_count: int) -> float:
    return byte_count / (1024.0 * 1024.0)


def read_png_dimensions(path: str) -> tuple[int, int]:
    with open(path, "rb") as f:
        header = f.read(24)
    if len(header) < 24 or header[:8] != b"\x89PNG\r\n\x1a\n":
        raise RuntimeError(f"Not a valid PNG file: {path}")
    return struct.unpack(">II", header[16:24])


def resolve_bench_dir(explicit_dir: str | None) -> str:
    candidates = []
    if explicit_dir:
        candidates.append(os.path.abspath(explicit_dir))
    else:
        candidates.append(BENCH_DIR)
        try:
            proc = subprocess.run(
                ["git", "rev-parse", "--git-common-dir"],
                cwd=ROOT,
                capture_output=True,
                text=True,
                check=True,
            )
            common_git = proc.stdout.strip()
            if common_git:
                common_root = os.path.dirname(os.path.abspath(os.path.join(ROOT, common_git)))
                fallback_bench = os.path.join(common_root, "benchmarks")
                if fallback_bench not in candidates:
                    candidates.append(fallback_bench)
        except (OSError, subprocess.CalledProcessError):
            pass

    for candidate in candidates:
        if all(os.path.isfile(os.path.join(candidate, name)) for name in REQUIRED_JSONS):
            return candidate

    missing = [name for name in REQUIRED_JSONS if not os.path.isfile(os.path.join(candidates[0], name))]
    raise FileNotFoundError(
        f"Missing benchmark JSON file(s) in {candidates[0]}: {', '.join(missing)}. "
        "Run benchmarks/compare_industry.py, benchmarks/bench_v2.py, and "
        "benchmarks/update_charts.py --measure-throughput first, or pass --bench-dir."
    )


def find_browser() -> str:
    env_browser = os.environ.get("SQUISHDB_BROWSER")
    if env_browser and os.path.isfile(env_browser):
        return env_browser

    for name in (
        "google-chrome",
        "chrome",
        "chromium",
        "chromium-browser",
        "msedge",
        "microsoft-edge",
    ):
        found = shutil.which(name)
        if found:
            return found

    static_paths = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ]
    for path in static_paths:
        if os.path.isfile(path):
            return path

    raise RuntimeError(
        "No headless Chromium browser found (Chrome, Chromium, or Edge). "
        "Install Chrome/Edge or set SQUISHDB_BROWSER to the browser executable."
    )


def render_html_to_png(
    browser: str,
    html_content: str,
    out_path: str,
    width: int,
    height: int,
    scale: int = 1,
    transparent: bool = False,
) -> tuple[int, int, int]:
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="squishdb_assets_") as td:
        html_path = os.path.join(td, "render.html")
        tmp_png = os.path.join(td, "render.png")
        with open(html_path, "w", encoding="utf-8", newline="\n") as f:
            f.write(html_content)

        url = "file:///" + html_path.replace(os.sep, "/")
        cmd = [
            browser,
            "--headless=new",
            "--disable-gpu",
            "--no-first-run",
            "--no-default-browser-check",
            "--disable-extensions",
            "--hide-scrollbars",
            f"--force-device-scale-factor={scale}",
            f"--window-size={width},{height}",
            f"--screenshot={tmp_png}",
        ]
        if transparent:
            cmd.append("--default-background-color=00000000")
        cmd.append(url)

        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
        if proc.returncode != 0 or not os.path.isfile(tmp_png):
            raise RuntimeError(
                f"Browser screenshot failed (rc={proc.returncode}) for {out_path}:\n"
                f"{proc.stderr.strip()}"
            )

        actual_w, actual_h = read_png_dimensions(tmp_png)
        expected_w, expected_h = width * scale, height * scale
        if (actual_w, actual_h) != (expected_w, expected_h):
            raise RuntimeError(
                f"Unexpected PNG dimensions for {out_path}: "
                f"got {actual_w}x{actual_h}, expected {expected_w}x{expected_h}"
            )

        shutil.copyfile(tmp_png, out_path)

    return actual_w, actual_h, os.path.getsize(out_path)


def parse_svg_size(svg_text: str) -> tuple[int, int]:
    root = ET.fromstring(svg_text)
    view_box = root.attrib.get("viewBox")
    if view_box:
        parts = [float(p) for p in re.split(r"[\s,]+", view_box.strip()) if p]
        if len(parts) == 4:
            return int(round(parts[2])), int(round(parts[3]))
    w = int(round(float(re.sub(r"[^0-9.]", "", root.attrib["width"]))))
    h = int(round(float(re.sub(r"[^0-9.]", "", root.attrib["height"]))))
    return w, h


def render_svg_chart_to_png(browser: str, svg_path: str, out_path: str, scale: int = 2) -> tuple[int, int, int]:
    with open(svg_path, "r", encoding="utf-8") as f:
        svg_text = f.read()
    width, height = parse_svg_size(svg_text)
    page = f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  * {{ box-sizing: border-box; margin: 0; padding: 0; }}
  html, body {{
    width: {width}px;
    height: {height}px;
    overflow: hidden;
    background: transparent;
  }}
  svg {{
    display: block;
    width: {width}px;
    height: {height}px;
  }}
</style>
</head>
<body>
{svg_text}
</body>
</html>
"""
    return render_html_to_png(
        browser=browser,
        html_content=page,
        out_path=out_path,
        width=width,
        height=height,
        scale=scale,
        transparent=True,
    )


def build_social_preview_html(v2: dict, industry: dict, tp: dict) -> str:
    iot = next(x for x in v2["clustering"] if "IoT" in x["label"])
    logs = next(x for x in industry["workloads"] if "JSON Logs" in x["label"])
    ecom = next(x for x in industry["workloads"] if "E-Commerce" in x["label"])

    datasets = [
        {
            "name": "IoT 150k clustered",
            "sqlite_mb": mb(iot["sqlite_bytes"]),
            "parquet_mb": mb(iot["parquet_clustered_bytes"]),
            "squish_mb": mb(iot["squish_clustered_bytes"]),
            "ratio": iot["sqlite_bytes"] / iot["squish_clustered_bytes"],
        },
        {
            "name": "JSON Logs 80k",
            "sqlite_mb": mb(logs["sqlite"]),
            "parquet_mb": mb(logs["parquet_zstd9"]),
            "squish_mb": mb(logs["squish_balanced"]),
            "ratio": logs["sqlite"] / logs["squish_balanced"],
        },
        {
            "name": "E-Commerce 100k",
            "sqlite_mb": mb(ecom["sqlite"]),
            "parquet_mb": mb(ecom["parquet_zstd9"]),
            "squish_mb": mb(ecom["squish_balanced"]),
            "ratio": ecom["sqlite"] / ecom["squish_balanced"],
        },
    ]

    gb_sq_ms = warm(v2["analytics"], "sqlite")["median"]
    gb_sh_ms = warm(v2["analytics"], "squish")["median"]
    gb_speedup = gb_sq_ms / gb_sh_ms

    bulk_rps = tp["bulk_pax_checkpoint_rps"]
    bulk_rps_m = bulk_rps / 1_000_000.0

    # Chart geometry inside the right card (scale: 0 to 15 MB across 330 px -> 22 px/MB)
    axis_max_mb = 15.0
    max_bar_px = 330.0

    def bar_w(val_mb: float) -> str:
        px = max(7.0, (val_mb / axis_max_mb) * max_bar_px)
        return f"{px:.1f}px"

    rows_html = []
    for ds in datasets:
        name = html.escape(ds["name"])
        ratio_text = f"{ds['ratio']:.1f}x smaller"
        sq_mb = ds["sqlite_mb"]
        pq_mb = ds["parquet_mb"]
        sh_mb = ds["squish_mb"]
        rows_html.append(
            f"""
            <div class="ds-row">
              <div class="ds-meta">
                <div class="ds-name">{name}</div>
                <div class="ds-ratio">{ratio_text}</div>
              </div>
              <div class="ds-bars">
                <div class="bar-line">
                  <div class="bar bar-sqlite" style="width: {bar_w(sq_mb)};"></div>
                  <span class="bar-val">{sq_mb:.2f} MB</span>
                </div>
                <div class="bar-line">
                  <div class="bar bar-parquet" style="width: {bar_w(pq_mb)};"></div>
                  <span class="bar-val">{pq_mb:.2f} MB</span>
                </div>
                <div class="bar-line">
                  <div class="bar bar-squish" style="width: {bar_w(sh_mb)};"></div>
                  <span class="bar-val bar-val-sq">{sh_mb:.2f} MB</span>
                </div>
              </div>
            </div>
            """
        )

    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<style>
  * {{
    box-sizing: border-box;
    margin: 0;
    padding: 0;
  }}

  html, body {{
    width: 1280px;
    height: 640px;
    overflow: hidden;
    background: #0b0f14;
    color: #e6edf3;
    font-family: system-ui, -apple-system, 'Segoe UI', sans-serif;
    -webkit-font-smoothing: antialiased;
  }}

  .canvas {{
    position: relative;
    width: 1280px;
    height: 640px;
    padding: 52px 58px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 44px;
    background:
      radial-gradient(680px 440px at 82% 28%, rgba(46, 160, 67, 0.12), transparent 72%),
      radial-gradient(520px 360px at 14% 88%, rgba(31, 111, 235, 0.08), transparent 72%),
      #0b0f14;
  }}

  .grid-overlay {{
    position: absolute;
    inset: 0;
    background-image:
      linear-gradient(to right, rgba(48, 54, 61, 0.22) 1px, transparent 1px),
      linear-gradient(to bottom, rgba(48, 54, 61, 0.22) 1px, transparent 1px);
    background-size: 40px 40px;
    mask-image: radial-gradient(ellipse 85% 85% at 50% 50%, rgba(0, 0, 0, 0.55), transparent 88%);
    pointer-events: none;
  }}

  .top-accent {{
    position: absolute;
    top: 0;
    left: 0;
    right: 0;
    height: 3px;
    background: linear-gradient(90deg, #2ea043 0%, #3fb950 45%, #1f6feb 100%);
  }}

  .left {{
    position: relative;
    z-index: 1;
    width: 492px;
    display: flex;
    flex-direction: column;
    justify-content: center;
  }}

  .brand-row {{
    display: flex;
    align-items: center;
    gap: 12px;
    margin-bottom: 22px;
  }}

  .logo-box {{
    width: 42px;
    height: 42px;
    border-radius: 10px;
    background: #0d1117;
    border: 1px solid #30363d;
    display: flex;
    align-items: center;
    justify-content: center;
    box-shadow: 0 0 0 1px rgba(63, 185, 80, 0.14);
  }}

  .eyebrow {{
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 13px;
    font-weight: 600;
    letter-spacing: 0.08em;
    text-transform: uppercase;
    color: #3fb950;
  }}

  .title-row {{
    display: flex;
    align-items: baseline;
    gap: 14px;
    margin-bottom: 16px;
  }}

  h1 {{
    font-size: 66px;
    font-weight: 700;
    line-height: 1.04;
    letter-spacing: -0.03em;
    color: #f0f6fc;
  }}

  .subtitle {{
    font-size: 24px;
    font-weight: 400;
    line-height: 1.38;
    color: #9198a1;
    margin-bottom: 32px;
    max-width: 460px;
  }}

  .pills {{
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 11px;
    margin-bottom: 30px;
  }}

  .pill {{
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 11px 14px;
    background: #0d1117;
    border: 1px solid #30363d;
    border-radius: 8px;
    font-size: 14px;
    font-weight: 500;
    color: #c9d1d9;
    white-space: nowrap;
  }}

  .pill-dot {{
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: #3fb950;
    flex-shrink: 0;
  }}

  .footer-meta {{
    display: flex;
    align-items: center;
    gap: 14px;
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 13px;
    color: #6e7681;
  }}

  .footer-sep {{
    width: 4px;
    height: 4px;
    border-radius: 50%;
    background: #30363d;
  }}

  .right {{
    position: relative;
    z-index: 1;
    width: 628px;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }}

  .chart-card {{
    background: #0d1117;
    border: 1px solid #30363d;
    border-radius: 12px;
    padding: 20px 24px 16px 24px;
  }}

  .chart-head {{
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    margin-bottom: 12px;
  }}

  .chart-title {{
    font-size: 16px;
    font-weight: 600;
    color: #e6edf3;
  }}

  .chart-unit {{
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 11.5px;
    color: #8b949e;
  }}

  .legend {{
    display: flex;
    align-items: center;
    gap: 20px;
    margin-bottom: 18px;
    padding-bottom: 12px;
    border-bottom: 1px solid #21262d;
  }}

  .legend-item {{
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12.5px;
    font-weight: 500;
    color: #9198a1;
  }}

  .swatch {{
    width: 10px;
    height: 10px;
    border-radius: 2px;
  }}

  .swatch-sqlite {{ background: #6e7681; }}
  .swatch-parquet {{ background: #d29922; }}
  .swatch-squish {{ background: #2ea043; }}

  .ds-area {{
    position: relative;
  }}

  .chart-gridlines {{
    position: absolute;
    top: -4px;
    bottom: 20px;
    left: 164px;
    width: 330px;
    pointer-events: none;
  }}

  .grid-v {{
    position: absolute;
    top: 0;
    bottom: 0;
    width: 1px;
    background: #21262d;
  }}

  .ds-list {{
    position: relative;
    z-index: 1;
    display: flex;
    flex-direction: column;
    gap: 15px;
  }}

  .ds-row {{
    display: flex;
    align-items: center;
    gap: 16px;
  }}

  .ds-meta {{
    width: 148px;
    flex-shrink: 0;
  }}

  .ds-name {{
    font-size: 13.5px;
    font-weight: 600;
    color: #e6edf3;
    margin-bottom: 4px;
  }}

  .ds-ratio {{
    display: inline-block;
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 11.5px;
    font-weight: 600;
    color: #3fb950;
    background: rgba(46, 160, 67, 0.14);
    border: 1px solid rgba(63, 185, 80, 0.3);
    border-radius: 5px;
    padding: 2px 7px;
  }}

  .ds-bars {{
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 5px;
  }}

  .axis-row {{
    position: relative;
    height: 16px;
    margin-top: 10px;
    margin-left: 164px;
    width: 330px;
  }}

  .axis-tick {{
    position: absolute;
    top: 0;
    transform: translateX(-50%);
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 10.5px;
    color: #6e7681;
    white-space: nowrap;
  }}

  .bar-line {{
    display: flex;
    align-items: center;
    gap: 8px;
    height: 13px;
  }}

  .bar {{
    height: 10px;
    border-radius: 2px;
    flex-shrink: 0;
  }}

  .bar-sqlite {{ background: #6e7681; }}
  .bar-parquet {{ background: #d29922; }}
  .bar-squish {{ background: #2ea043; }}

  .bar-val {{
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 11.5px;
    font-weight: 500;
    color: #c9d1d9;
    white-space: nowrap;
  }}

  .bar-val-sq {{
    font-weight: 700;
    color: #3fb950;
  }}

  .stats-grid {{
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 16px;
  }}

  .stat-card {{
    background: #0d1117;
    border: 1px solid #30363d;
    border-radius: 12px;
    padding: 18px 20px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }}

  .stat-top {{
    display: flex;
    align-items: baseline;
    gap: 9px;
  }}

  .stat-num {{
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 28px;
    font-weight: 700;
    letter-spacing: -0.02em;
    color: #3fb950;
    line-height: 1.1;
  }}

  .stat-num-blue {{
    color: #58a6ff;
  }}

  .stat-label {{
    font-size: 14px;
    font-weight: 600;
    color: #e6edf3;
  }}

  .stat-detail {{
    font-family: 'Cascadia Mono', ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 12px;
    color: #8b949e;
    white-space: nowrap;
  }}
</style>
</head>
<body>
  <div class="canvas">
    <div class="grid-overlay"></div>
    <div class="top-accent"></div>

    <div class="left">
      <div class="brand-row">
        <div class="logo-box" aria-hidden="true">
          <svg width="24" height="24" viewBox="0 0 24 24" fill="none">
            <rect x="2" y="3" width="20" height="4" rx="1.5" fill="#6e7681"/>
            <rect x="2" y="10" width="13" height="4" rx="1.5" fill="#d29922"/>
            <rect x="2" y="17" width="7" height="4" rx="1.5" fill="#3fb950"/>
            <path d="M21 19H13M13 19L16 16M13 19L16 22" stroke="#3fb950" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>
          </svg>
        </div>
        <span class="eyebrow">Rust Embedded SQL</span>
      </div>

      <div class="title-row">
        <h1>SquishDB</h1>
      </div>

      <p class="subtitle">Single-file embedded SQL database in Rust</p>

      <div class="pills">
        <div class="pill"><span class="pill-dot"></span>PAX-v4 columnar</div>
        <div class="pill"><span class="pill-dot"></span>Bit-exact lossless</div>
        <div class="pill"><span class="pill-dot"></span>~4.5 MB Rust library</div>
        <div class="pill"><span class="pill-dot"></span>Pure-Rust SQLite migrate</div>
      </div>

      <div class="footer-meta">
        <span>github.com/F1nnD3v/squishdb</span>
        <span class="footer-sep"></span>
        <span>MIT License</span>
      </div>
      <div class="footer-meta" style="margin-top: 8px;">{measured_note(v2["run"], tp["run"])}</div>
    </div>

    <div class="right">
      <div class="chart-card">
        <div class="chart-head">
          <span class="chart-title">Disk size on identical rows</span>
          <span class="chart-unit">MB, lower is better</span>
        </div>

        <div class="legend">
          <div class="legend-item"><span class="swatch swatch-sqlite"></span>SQLite (vacuumed)</div>
          <div class="legend-item"><span class="swatch swatch-parquet"></span>Parquet (Zstd L9)</div>
          <div class="legend-item"><span class="swatch swatch-squish"></span>SquishDB</div>
        </div>

        <div class="ds-area">
          <div class="chart-gridlines" aria-hidden="true">
            <div class="grid-v" style="left: 0px;"></div>
            <div class="grid-v" style="left: 110px;"></div>
            <div class="grid-v" style="left: 220px;"></div>
            <div class="grid-v" style="left: 330px;"></div>
          </div>

          <div class="ds-list">
            {''.join(rows_html)}
          </div>

          <div class="axis-row">
            <span class="axis-tick" style="left: 0px;">0 MB</span>
            <span class="axis-tick" style="left: 110px;">5 MB</span>
            <span class="axis-tick" style="left: 220px;">10 MB</span>
            <span class="axis-tick" style="left: 330px;">15 MB</span>
          </div>
        </div>
      </div>

      <div class="stats-grid">
        <div class="stat-card">
          <div class="stat-top">
            <span class="stat-num">{gb_speedup:.2f}x</span>
            <span class="stat-label">faster GROUP BY</span>
          </div>
          <div class="stat-detail">{gb_sh_ms:.2f} ms vs {gb_sq_ms:.2f} ms (100k rows)</div>
        </div>

        <div class="stat-card">
          <div class="stat-top">
            <span class="stat-num stat-num-blue">{bulk_rps_m:.2f}M</span>
            <span class="stat-label">rows/s bulk PAX</span>
          </div>
          <div class="stat-detail">PAX-v4 + parallel checkpoint</div>
        </div>
      </div>
    </div>
  </div>
</body>
</html>
"""


def main():
    parser = argparse.ArgumentParser(
        description="Generate SquishDB social preview and 2x retina benchmark chart PNGs."
    )
    parser.add_argument(
        "--bench-dir",
        default=None,
        help="Directory containing v2_results.json, industry_results.json, and throughput_results.json.",
    )
    args = parser.parse_args()

    bench_dir = resolve_bench_dir(args.bench_dir)
    browser = find_browser()

    with open(os.path.join(bench_dir, "v2_results.json"), "r", encoding="utf-8") as f:
        v2 = json.load(f)
    require_verified(v2)
    with open(os.path.join(bench_dir, "industry_results.json"), "r", encoding="utf-8") as f:
        industry = json.load(f)
    tp = load_throughput(os.path.join(bench_dir, "throughput_results.json"))

    os.makedirs(ASSETS_DIR, exist_ok=True)

    social_html = build_social_preview_html(v2, industry, tp)
    social_out = os.path.join(ASSETS_DIR, "social-preview.png")
    sw, sh, sb = render_html_to_png(
        browser=browser,
        html_content=social_html,
        out_path=social_out,
        width=1280,
        height=640,
        scale=1,
        transparent=False,
    )

    storage_svg = os.path.join(CHARTS_DIR, "storage-comparison.svg")
    storage_out = os.path.join(ASSETS_DIR, "storage-comparison.png")
    stw, sth, stb = render_svg_chart_to_png(browser, storage_svg, storage_out, scale=2)

    speed_svg = os.path.join(CHARTS_DIR, "speed-comparison.svg")
    speed_out = os.path.join(ASSETS_DIR, "speed-comparison.png")
    spw, sph, spb = render_svg_chart_to_png(browser, speed_svg, speed_out, scale=2)

    real_svg = os.path.join(CHARTS_DIR, "real-workloads.svg")
    real_out = os.path.join(ASSETS_DIR, "real-workloads.png")
    rw, rh, rb = render_svg_chart_to_png(browser, real_svg, real_out, scale=2)

    print(f"Renderer: {browser}")
    print(f"Benchmarks: {bench_dir}")
    print(f"  {os.path.relpath(social_out, ROOT)}: {sw}x{sh} px, {sb:,} bytes")
    print(f"  {os.path.relpath(storage_out, ROOT)}: {stw}x{sth} px, {stb:,} bytes")
    print(f"  {os.path.relpath(speed_out, ROOT)}: {spw}x{sph} px, {spb:,} bytes")
    print(f"  {os.path.relpath(real_out, ROOT)}: {rw}x{rh} px, {rb:,} bytes")


if __name__ == "__main__":
    main()
