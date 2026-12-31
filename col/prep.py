import json, os, shutil, subprocess, sys
from pathlib import Path
sys.path.insert(0, "benchmarks"); import real_world as w; from real_presets import dialect
os.makedirs("st", exist_ok=True); Q = []
for p in ("flights", "nyc-taxi", "gharchive", "tpch", "clickbench"):
    a = w.parse_args(["--preset", p, "--data-dir", "data"]); cfg = dict(w.PRESETS[p])
    files = [w.fetch(s, a.data_dir)[0] for s in w.preset_sources(p, a.scale)]
    T, _ = w.write_tables(w.read_tables(a, cfg, files, Path("st")), None, Path(f"st/parquet-{p}"))
    Q += [[p, q.name, dialect(q.sql, "squishdb")] for q in w.preset_queries(a, cfg, T)[0] if not q.unsupported]
    for t in T:
        s = Path(f"st/{t['name']}.stream"); w.write_stream(t, s)
        with open(s, "rb") as f: subprocess.run([os.path.abspath("out/base/squishdb"), "import-bin", f"st/{p}.db", "balanced"], stdin=f, check=True, capture_output=True)
        s.unlink()
    shutil.rmtree("data", ignore_errors=True); shutil.rmtree(f"st/parquet-{p}")
json.dump(Q, open("st/q.json", "w")); print(len(Q), "queries"); assert len(Q) == 74
