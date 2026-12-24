#!/usr/bin/env python3
"""
Writes the INTEGER and REAL columns of a dataset for tests/experiment_82_stored_size.rs.

    python3 benchmarks/export_columns.py columns synthetic flights nyc-taxi gharchive tpch clickbench

`synthetic` is the bench_v2.py data. The other names are presets of real_world.py. Each column becomes
one file, `.i` for INTEGER and `.r` for REAL, with at most 16 evenly spaced pages of 16,384 rows. A page
is a u32 count and that many 8-byte values without the NULLs, all little-endian.
"""

import struct
import sys
import tempfile
from argparse import Namespace
from pathlib import Path

import pyarrow as pa

import real_world as rw
from bench_v2 import gen_multidevice_iot
from compare_sqlite import COL_INT, COL_REAL, COL_TEXT, gen_app_logs, gen_ecommerce, gen_high_entropy_mixed

PAGE_ROWS, MAX_PAGES = 16_384, 16
ARROW = {COL_INT: pa.int64(), COL_REAL: pa.float64(), COL_TEXT: pa.string()}
SYNTHETIC = (
    ("syn-iot", gen_multidevice_iot, "device_id,ts_sec"),
    ("syn-logs", gen_app_logs, "service,endpoint,level,ts_ms"),
    ("syn-orders", gen_ecommerce, "country,status,category,created_ts"),
    ("syn-mixed", gen_high_entropy_mixed, None),
)


def write_columns(out: Path, dataset: str, table: str, data: pa.Table) -> None:
    starts = range(0, data.num_rows, PAGE_ROWS)
    if len(starts) > MAX_PAGES:
        starts = [starts[i * len(starts) // MAX_PAGES] for i in range(MAX_PAGES)]
    for field in data.schema:
        if pa.types.is_integer(field.type):
            suffix, code, kind = "i", "q", pa.int64()
        elif pa.types.is_floating(field.type):
            suffix, code, kind = "r", "d", pa.float64()
        else:
            continue
        with open(out / f"{dataset}~{table}~{field.name}.{suffix}", "wb") as f:
            for start in starts:
                values = data[field.name].slice(start, PAGE_ROWS).drop_null().cast(kind).to_pylist()
                f.write(struct.pack(f"<I{len(values)}{code}", len(values), *values))


def main() -> None:
    out = Path(sys.argv[1])
    out.mkdir(parents=True, exist_ok=True)
    for name in sys.argv[2:]:
        if name == "synthetic":
            for dataset, generate, keys in SYNTHETIC:
                cols, rows = generate()
                data = pa.table([pa.array(c, ARROW[d[1]]) for c, d in zip(zip(*rows), cols)], names=[d[0] for d in cols])
                write_columns(out, dataset, "original", data)
                if keys:
                    order = [(k, "ascending") for k in keys.split(",")]
                    write_columns(out, dataset, "clustered", data.sort_by(order))
            continue
        cfg = rw.PRESETS[name]
        args = Namespace(preset=name, scale=cfg.get("scale", 1), data_dir=rw.BENCH_DIR / "data", delimiter=",", ts_format=None)
        files = [rw.fetch(source, args.data_dir)[0] for source in rw.preset_sources(name, args.scale)]
        with tempfile.TemporaryDirectory() as work:
            tables: dict[str, list[pa.Table]] = {}
            for table, part in rw.read_tables(args, cfg, files, Path(work)):
                numeric = [f.name for f in part.schema if pa.types.is_integer(f.type) or pa.types.is_floating(f.type)]
                tables.setdefault(table, []).append(part.select(numeric))
            for table, parts in tables.items():
                write_columns(out, name, table, pa.concat_tables(parts, promote_options="permissive"))


if __name__ == "__main__":
    main()
