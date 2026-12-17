#!/usr/bin/env python3
"""Build a self-contained PEP 427 Python wheel bundling libsquishdb.

Uses Python standard library only so CI runners need no extra build tooling.
The shared library is placed inside `squishdb/` where `squishdb/_ffi.py`
discovers it automatically without requiring a Rust compiler on the user machine.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
from pathlib import Path
import re
import zipfile

ROOT = Path(__file__).resolve().parent.parent
PY_PKG_DIR = ROOT / "bindings" / "python" / "squishdb"
README_PATH = ROOT / "README.md"
LICENSE_PATH = ROOT / "LICENSE"


def normalize_pep440(version: str) -> str:
    """Convert Cargo SemVer pre-release tags like 0.5.0-alpha.3 to PEP 440 0.5.0a3."""
    v = version.lstrip("v").strip()
    m = re.fullmatch(r"(\d+\.\d+\.\d+)-(alpha|beta|rc)\.(\d+)", v)
    if m:
        prefix = {"alpha": "a", "beta": "b", "rc": "rc"}[m.group(2)]
        return f"{m.group(1)}{prefix}{m.group(3)}"
    return v


def sha256_b64(data: bytes) -> str:
    digest = hashlib.sha256(data).digest()
    return "sha256=" + base64.urlsafe_b64encode(digest).rstrip(b"=").decode("ascii")


def build_wheel(version: str, platform_tag: str, lib_path: Path, out_dir: Path) -> Path:
    if not lib_path.is_file():
        raise FileNotFoundError(f"Native library not found: {lib_path}")

    pep_ver = normalize_pep440(version)
    dist = "squishdb"
    wheel_name = f"{dist}-{pep_ver}-py3-none-{platform_tag}.whl"
    out_dir.mkdir(parents=True, exist_ok=True)
    wheel_path = out_dir / wheel_name

    dist_info = f"{dist}-{pep_ver}.dist-info"
    readme = README_PATH.read_text(encoding="utf-8")

    metadata = (
        "Metadata-Version: 2.1\n"
        f"Name: {dist}\n"
        f"Version: {pep_ver}\n"
        "Summary: Embedded single-file SQL database in Rust with PAX-v4 columnar compression (DB-API 2.0 + bulk API).\n"
        "Home-page: https://f1nnd3v.github.io/squishdb/\n"
        "License: MIT\n"
        "Project-URL: Repository, https://github.com/F1nnD3v/squishdb\n"
        "Project-URL: Documentation, https://f1nnd3v.github.io/squishdb/\n"
        "Project-URL: Changelog, https://github.com/F1nnD3v/squishdb/blob/main/CHANGELOG.md\n"
        "Keywords: database,embedded,sql,compression,columnar,squishdb\n"
        "Requires-Python: >=3.8\n"
        "Description-Content-Type: text/markdown\n"
        "\n"
        f"{readme}"
    ).encode("utf-8")

    wheel_meta = (
        "Wheel-Version: 1.0\n"
        "Generator: squishdb-build-wheel\n"
        "Root-Is-Purelib: false\n"
        f"Tag: py3-none-{platform_tag}\n"
    ).encode("utf-8")

    entries: list[tuple[str, bytes, int]] = []

    for py_file in sorted(PY_PKG_DIR.glob("*.py")):
        entries.append((f"{dist}/{py_file.name}", py_file.read_bytes(), 0o644))

    lib_mode = 0o755 if lib_path.suffix in (".so", ".dylib") else 0o644
    entries.append((f"{dist}/{lib_path.name}", lib_path.read_bytes(), lib_mode))

    entries.append((f"{dist_info}/METADATA", metadata, 0o644))
    entries.append((f"{dist_info}/WHEEL", wheel_meta, 0o644))
    if LICENSE_PATH.is_file():
        entries.append((f"{dist_info}/LICENSE", LICENSE_PATH.read_bytes(), 0o644))

    record_lines: list[str] = []
    with zipfile.ZipFile(wheel_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for arcname, data, mode in entries:
            info = zipfile.ZipInfo(arcname, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = (0o100000 | mode) << 16
            zf.writestr(info, data)
            record_lines.append(f"{arcname},{sha256_b64(data)},{len(data)}")

        record_arc = f"{dist_info}/RECORD"
        record_lines.append(f"{record_arc},,")
        record_bytes = ("\n".join(record_lines) + "\n").encode("utf-8")
        rec_info = zipfile.ZipInfo(record_arc, date_time=(2026, 1, 1, 0, 0, 0))
        rec_info.compress_type = zipfile.ZIP_DEFLATED
        rec_info.external_attr = (0o100000 | 0o644) << 16
        zf.writestr(rec_info, record_bytes)

    return wheel_path


def main() -> None:
    parser = argparse.ArgumentParser(description="Build a platform wheel for squishdb.")
    parser.add_argument("--version", required=True, help="Release version (e.g. 0.5.0-alpha.3 or 0.5.0a3)")
    parser.add_argument("--platform-tag", required=True, help="PEP 427 platform tag (e.g. win_amd64, manylinux_2_35_x86_64)")
    parser.add_argument("--lib", required=True, type=Path, help="Path to libsquishdb.{so,dylib} or squishdb.dll")
    parser.add_argument("--out-dir", default=Path("dist/wheels"), type=Path, help="Output directory")
    args = parser.parse_args()

    whl = build_wheel(args.version, args.platform_tag, args.lib, args.out_dir)
    print(f"Built {whl} ({whl.stat().st_size:,} bytes)")


if __name__ == "__main__":
    main()
