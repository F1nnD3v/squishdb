#!/usr/bin/env python3
"""Checks file-format compatibility against the published release binaries.

  python3 scripts/format_compat.py check --bin target/release/squishdb
  python3 scripts/format_compat.py generate

`check` compares the committed fixtures with their recorded SHA-256, then runs every
published release against files written by the current build and against a file in a
future format. `generate` writes missing fixtures and never replaces an existing one.

Runs on x86_64 Linux. See docs/FILE_FORMAT.md for the policy.
"""

import argparse
import ctypes
import hashlib
import io
import json
import os
import select
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "tests" / "fixtures" / "format"
MANIFEST = FIXTURES / "MANIFEST.json"
URL = "https://github.com/F1nnD3v/squishdb/releases/download/{tag}/{name}.tar.gz"
# SHA-256 of each release archive, as published in its SHA256SUMS.txt.
RELEASES = {
    "v0.5.0-alpha.1": "c501f5043d1dff9dc1296e675bc9909b7d9136504e083ac2789957b964b79ba1",
    "v0.5.0-alpha.2": "61d05b6e10ae2ad44abf1b151e1f9378924ee3e33a39277e77a19b701b434f63",
    "v0.5.0-alpha.3": "f96cc36083ad36cda10be9fb60c205e69c5dcf1742976ce7ad559d3b19e81cfa",
    "v0.6.0-alpha.1": "a1743b7a7abb664c1fea5f345bc0e536ce093099f3400bc70c2b9d7c5d57ab3a",
    "v0.6.0-alpha.2": "3ab7ac53a850b2c5b26878ca305fc6800f675c9aa5e246a97311d458df70dca4",
    "v0.6.0-alpha.3": "4f9d3f1d7c4ea75d7403d9e7da905292729c40d71825b4824548f5befaaabfe2",
    "v0.6.0-alpha.4": "5e3f23eaad55be41c8d21bc4a917e0571ae2b860196113cb96f5f7d768c22853",
    "v0.6.0-alpha.5": "58eb00c58e66577cc63e3ae4bbe348d2e6e2f56f65e43a62fb9668cec7f36e93",
    "v0.6.0-alpha.6": "097c43990e4494367c5cc3ef98b331ee8bf85bfa239d36d79b9ddf08a0129f1b",
    "v0.6.0-alpha.7": "26a1cbec9608db2752e68d2d6ed6e4ade66e312d3694fb719348383da9c5ec20",
}
# No binary was published for format v4, so its writer is built from the first public commit.
V4_NAME = "v0.4.0-alpha.1"
V4_COMMIT = "a006afaf46b36dcc8b4f93cf895b5515f71e4ace"
# LARGE needs more than one 4,096-row page and more than one 4,096-entry index block.
LARGE, SMALL = 4200, 200

# ---------------------------------------------------------------------------
# Known contents. The expected rows come from this model, not from SquishDB.
# ---------------------------------------------------------------------------


class Real(int):
    """A REAL held as its IEEE-754 bits, because Python may alter NaN payloads."""


def real(x):
    return Real(struct.unpack("<Q", struct.pack("<d", x))[0])


SCALARS = [
    # id, i, r, t, b
    [1, 0, real(0.0), "", b""],
    [2, -1, real(-0.0), "ascii", b"\x00"],
    [3, -(2**63), real(0.1), "Gr\u00fc\u00dfe \U0001f980", b"\x00\xff\x00\xff"],
    [4, 2**63 - 1, real(1.7976931348623157e308), "it's quoted", bytes(range(256))],
    [5, 2**53 + 1, Real(1), "line\nbreak\ttab", b"\xde\xad\xbe\xef"],
    [6, None, None, None, None],
    [7, 42, Real(0x7FF0000000000000), "x" * 70, None],
    [8, -42, Real(0xFFF0000000000000), None, b"tail"],
    [9, None, Real(0x7FF8000000000000), "nan", b"n"],
    [10, 7, Real(0xFFF8000000000001), "nan payload", b"p"],
]
KINDS = ["login", "view", "buy"]


def event(i):
    kind = None if i % 11 == 0 else KINDS[i % 3]
    return [i, 1700000000 + i * 60, kind, real(i * 0.25), "c%05d" % i]


def history(v5):
    """Returns (statements before the clean close, statements after it)."""
    hash_kw = "USING HASH " if v5 else ""
    first = [
        f"CREATE INDEX events_code ON events {hash_kw}(code);",
        "CREATE INDEX events_kind ON events (kind);",
        "CREATE INDEX scalars_i ON scalars (i);",
        "BEGIN; UPDATE events SET amount = -1.5, kind = 'edit' WHERE id = 5;"
        " DELETE FROM events WHERE id BETWEEN 101 AND 110; COMMIT;",
        "BEGIN; DELETE FROM scalars WHERE id = 1; ROLLBACK;",
        "ALTER TABLE scalars ADD COLUMN extra TEXT DEFAULT 'x';",
    ]
    last = [
        "BEGIN; INSERT INTO events VALUES (1000001, 1, 'late', 0.5, 'late1'),"
        " (1000002, 2, NULL, NULL, 'late2'); UPDATE events SET code = 'patched' WHERE id = 6;"
        " DELETE FROM events WHERE id = 7; COMMIT;",
        "BEGIN; INSERT INTO events VALUES (1000003, 3, 'gone', 0.0, 'gone'); ROLLBACK;",
        "INSERT INTO events VALUES (1000004, 4, 'late', 0.1, 'late4');",
        "CREATE INDEX scalars_t ON scalars (t);",
    ]
    if v5:
        first += [
            "CREATE TABLE parent (id INTEGER PRIMARY KEY, name TEXT NOT NULL, tmp INTEGER);",
            "CREATE TABLE child (id INTEGER PRIMARY KEY,"
            " parent_id INTEGER REFERENCES parent(id) ON DELETE CASCADE,"
            " qty INTEGER CHECK (qty > 0), note TEXT DEFAULT 'none');",
            "CREATE UNIQUE INDEX parent_name ON parent (name);",
            "CREATE INDEX child_pq ON child (parent_id, qty DESC);",
            "INSERT INTO parent VALUES (1, 'one', 10), (2, 'two', 20), (3, 'three', NULL);",
            "INSERT INTO child (id, parent_id, qty) VALUES (1, 1, 5), (2, 1, 9), (3, 2, 4), (4, 3, 1);",
        ]
        last += [
            "BEGIN; INSERT INTO child VALUES (5, 3, 8, 'kept'); SAVEPOINT s;"
            " INSERT INTO child VALUES (6, 3, 9, 'dropped'); ROLLBACK TO SAVEPOINT s; COMMIT;",
            "DELETE FROM parent WHERE id = 2;",
            "ALTER TABLE parent DROP COLUMN tmp;",
            "ALTER TABLE child RENAME COLUMN note TO remark;",
        ]
    return first, last


def expected(n, v5):
    events = {i: event(i) for i in range(1, n + 1) if not 101 <= i <= 110 and i != 7}
    events[5][2:4] = ["edit", real(-1.5)]
    events[6][4] = "patched"
    events[1000001] = [1000001, 1, "late", real(0.5), "late1"]
    events[1000002] = [1000002, 2, None, None, "late2"]
    events[1000004] = [1000004, 4, "late", real(0.1), "late4"]
    out = {"events": list(events.values()), "scalars": [r + ["x"] for r in SCALARS]}
    if v5:
        out["parent"] = [[1, "one"], [3, "three"]]
        out["child"] = [[1, 1, 5, "none"], [2, 1, 9, "none"], [4, 3, 1, "none"], [5, 3, 8, "kept"]]
    return out


def cell(v):
    if v is None:
        return "N"
    if isinstance(v, Real):
        return "R%016x" % v
    if isinstance(v, int):
        return "I%d" % v
    if isinstance(v, str):
        return "T" + v.encode().hex()
    return "B" + v.hex()


# ---------------------------------------------------------------------------
# Running a SquishDB binary
# ---------------------------------------------------------------------------


def run(binary, *args, stdin=None, ok=True):
    p = subprocess.run([str(binary), *map(str, args)], input=stdin, capture_output=True, timeout=120)
    if ok and p.returncode != 0:
        raise RuntimeError(f"{binary} {args}: {p.stderr.decode(errors='replace')}")
    return p


def import_table(binary, db, name, cols, rows):
    """Loads rows with `import-bin`, which carries exact IEEE-754 bits."""

    def text(s):
        return struct.pack("<I", len(s.encode())) + s.encode()

    out = [text(name), struct.pack("<I", len(cols))]
    for i, (col, ctype) in enumerate(cols):
        out += [text(col), bytes([ctype, 1 if i == 0 else 0])]
    out.append(struct.pack("<Q", len(rows)))
    for row in rows:
        for v in row:
            if v is None:
                out.append(b"\0")
            elif isinstance(v, Real):
                out.append(b"\2" + struct.pack("<Q", v))
            elif isinstance(v, int):
                out.append(b"\1" + struct.pack("<q", v))
            elif isinstance(v, str):
                out.append(b"\3" + text(v))
            else:
                out.append(b"\4" + struct.pack("<I", len(v)) + v)
    run(binary, "import-bin", db, stdin=b"".join(out))


def export_table(binary, db, name, width):
    r = io.BytesIO(run(binary, "export-bin", db, name).stdout)
    (count,) = struct.unpack("<Q", r.read(8))
    rows = []
    for _ in range(count):
        row = []
        for _ in range(width):
            tag = r.read(1)[0]
            if tag == 0:
                row.append(None)
            elif tag == 1:
                row.append(struct.unpack("<q", r.read(8))[0])
            elif tag == 2:
                row.append(Real(struct.unpack("<Q", r.read(8))[0]))
            else:
                (n,) = struct.unpack("<I", r.read(4))
                raw = r.read(n)
                row.append(raw.decode() if tag == 3 else raw)
        rows.append(row)
    assert not r.read(1), f"{name}: trailing export bytes after {rows[-1:]}"
    return sorted(rows, key=lambda row: row[0])


def load(binary, db, n):
    import_table(binary, db, "scalars", [("id", 1), ("i", 1), ("r", 2), ("t", 3), ("b", 4)], SCALARS)
    cols = [("id", 1), ("ts", 1), ("kind", 3), ("amount", 2), ("code", 3)]
    import_table(binary, db, "events", cols, [event(i) for i in range(1, n + 1)])


def leave_in_wal(binary, db, statements):
    """Runs statements in the REPL and kills it, so they stay in the WAL."""
    p = subprocess.Popen([str(binary), str(db)], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    for s in statements:
        p.stdin.write(s.encode() + b"\n")
    # Only the `.tables` list has `scalars` next to a comma, so by then every statement ran.
    p.stdin.write(b".tables\n")
    p.stdin.flush()
    seen = b""
    while b"scalars, " not in seen and b", scalars" not in seen:
        assert select.select([p.stdout], [], [], 30)[0], seen
        chunk = os.read(p.stdout.fileno(), 65536)
        assert chunk, (seen, p.stderr.read())
        seen += chunk
    p.kill()
    err = p.communicate()[1]
    assert not err, err


def write_files(binary, db, n, v5, killed):
    first, last = history(v5)
    load(binary, db, n)
    run(binary, db, "-c", "\n".join(first))
    if killed:
        leave_in_wal(binary, db, last)
        assert Path(f"{db}-wal").stat().st_size > 0
    else:
        run(binary, db, "-c", "\n".join(last))
        assert not Path(f"{db}-wal").exists()


def write_with_library(lib_path, db, n, page_rows):
    """Writes through the C ABI, the only released interface that sets the page size."""
    lib = ctypes.CDLL(str(lib_path))
    lib.squishdb_open_with_options.restype = ctypes.c_void_p
    lib.squishdb_open_with_options.argtypes = [ctypes.c_char_p, ctypes.c_int, ctypes.c_int] + [ctypes.c_size_t] * 4
    lib.squishdb_execute.restype = ctypes.c_void_p
    lib.squishdb_execute.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
    lib.squishdb_results_free.argtypes = [ctypes.c_void_p]
    lib.squishdb_close.argtypes = [ctypes.c_void_p]
    h = lib.squishdb_open_with_options(str(db).encode(), 1, 0, page_rows, 0, 0, 0)
    assert h
    first, last = history(True)
    for s in ["VACUUM;"] + first + last + ["CHECKPOINT;"]:
        r = lib.squishdb_execute(h, s.encode())
        assert r, s
        lib.squishdb_results_free(r)
    lib.squishdb_close(h)


# ---------------------------------------------------------------------------
# Release binaries
# ---------------------------------------------------------------------------


def sha256(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def fetch(tag, work):
    name = f"squishdb-{tag}-x86_64-unknown-linux-gnu"
    archive = work / f"{name}.tar.gz"
    with urllib.request.urlopen(URL.format(tag=tag, name=name), timeout=120) as r:
        archive.write_bytes(r.read())
    if sha256(archive) != RELEASES[tag]:
        raise RuntimeError(f"{archive.name} does not match its pinned SHA-256")
    with tarfile.open(archive) as t:
        t.extractall(work, filter="data")
    return work / name


def build_v4(work):
    src = work / "v4"
    src.mkdir()
    tar = subprocess.run(["git", "archive", V4_COMMIT], cwd=ROOT, check=True, capture_output=True).stdout
    with tarfile.open(fileobj=io.BytesIO(tar)) as t:
        t.extractall(src, filter="data")
    subprocess.run(["cargo", "build", "--release", "--locked"], cwd=src, check=True)
    return src / "target" / "release" / "squishdb"


# ---------------------------------------------------------------------------
# Commands
# ---------------------------------------------------------------------------


def generate(work):
    FIXTURES.mkdir(parents=True, exist_ok=True)
    manifest = json.loads(MANIFEST.read_text()) if MANIFEST.exists() else {}
    jobs = []
    for tag in [V4_NAME, *RELEASES]:
        jobs += [(tag, tag, LARGE), (f"{tag}-wal", tag, SMALL)]
    jobs.append(("v0.5.0-alpha.3-page64", "v0.5.0-alpha.3", SMALL))
    dirs = {}
    for name, tag, n in jobs:
        if name in manifest:
            continue
        v5 = tag != V4_NAME
        if tag not in dirs:
            dirs[tag] = fetch(tag, work) if v5 else build_v4(work)
        binary = dirs[tag] / "squishdb" if v5 else dirs[tag]
        db = work / f"{name}.sqdb"
        if name.endswith("-page64"):
            load(binary, db, n)
            write_with_library(dirs[tag] / "lib" / "libsquishdb.so", db, n, 64)
        else:
            write_files(binary, db, n, v5, name.endswith("-wal"))
        if v5:
            source = {"release": tag, "archive_sha256": RELEASES[tag]}
        else:
            source = {"built_from_commit": V4_COMMIT, "published_binary": False}
        files = {}
        for f in (db, Path(f"{db}-wal")):
            if f.exists():
                files[f.name] = sha256(f)
        manifest[name] = {
            "writer": source,
            "format": 5 if v5 else 4,
            "event_rows_loaded": n,
            "page_rows": 64 if name.endswith("-page64") else 4096,
            "sha256": files,
        }
    for entry in manifest.values():
        for name in entry["sha256"]:
            if not (FIXTURES / name).exists():
                shutil.copyfile(work / name, FIXTURES / name)
                print("wrote", name)
    MANIFEST.write_text(json.dumps(manifest, indent=2) + "\n")
    lines = [
        "\t".join([table, *map(cell, row)])
        for table, rows in expected(SMALL, True).items()
        if table != "events"
        for row in rows
    ]
    (FIXTURES / "expected.tsv").write_text("\n".join(lines) + "\n")


def assert_contents(binary, db, n, label):
    for table, rows in expected(n, True).items():
        got = export_table(binary, db, table, len(rows[0]))
        want = sorted(rows, key=lambda row: row[0])
        if [list(map(cell, r)) for r in got] != [list(map(cell, r)) for r in want]:
            raise AssertionError(f"{label}: table {table} differs")
    for code, i in (("patched", 6), ("late4", 1000004), (event(150)[4], 150)):
        out = run(binary, db, "-c", f"SELECT id FROM events WHERE code = '{code}';").stdout.decode()
        assert str(i) in out.split(), f"{label}: index lookup for {code} returned {out!r}"


def future_copy(src, dst):
    """Adds a superblock for the next format version to the inactive slot."""
    data = bytearray(src.read_bytes())
    slots = [(struct.unpack_from("<QIQ", data, o + 0)[1:], o) for o in (0, 512)]
    (version, generation), active = max(slots, key=lambda s: s[0][1])
    sb = bytearray(data[active : active + 512])
    sb[0:8] = b"SQSHDB%02d" % (version + 1)
    struct.pack_into("<IQ", sb, 8, version + 1, generation + 1)
    struct.pack_into("<I", sb, 508, zlib.crc32(sb[:508]))
    data[512 - active : 1024 - active] = sb
    dst.write_bytes(data)
    return version + 1


def check(work, current):
    current = Path(current).resolve()
    manifest = json.loads(MANIFEST.read_text())
    for entry in manifest.values():
        for name, digest in entry["sha256"].items():
            assert sha256(FIXTURES / name) == digest, f"{name} changed since it was recorded"
    print(f"ok: {len(manifest)} fixtures match MANIFEST.json")

    clean, killed = work / "clean.sqdb", work / "killed.sqdb"
    write_files(current, clean, LARGE, True, False)
    write_files(current, killed, SMALL, True, True)
    binaries = {tag: fetch(tag, work) / "squishdb" for tag in RELEASES}
    future = work / "future.sqdb"
    version = future_copy(clean, future)
    before = future.read_bytes()

    for tag, binary in binaries.items():
        for src, n in ((clean, LARGE), (killed, SMALL)):
            db = work / f"{tag}-{src.name}"
            shutil.copyfile(src, db)
            if Path(f"{src}-wal").exists():
                shutil.copyfile(f"{src}-wal", f"{db}-wal")
            assert_contents(binary, db, n, f"{tag} reading {src.name}")
            run(binary, db, "-c", "INSERT INTO events VALUES (2000000, 0, 'old', 1.0, 'old');")
            run(binary, db, "-c", "DELETE FROM events WHERE id = 2000000;")
            assert_contents(current, db, n, f"current build after {tag} wrote {src.name}")
        print(f"ok: {tag} reads and writes files from the current build")
    for tag, binary in {**binaries, "current build": current}.items():
        for args in (("export-bin", future, "events"), (future, "-c", "INSERT INTO parent VALUES (9, 'n');")):
            p = run(binary, *args, ok=False)
            assert p.returncode != 0, f"{tag} accepted a v{version} file"
            assert f"v{version} is newer than supported".encode() in p.stderr, p.stderr
            assert future.read_bytes() == before, f"{tag} changed a v{version} file"
            assert not Path(f"{future}-wal").exists(), f"{tag} created a WAL for a v{version} file"
        print(f"ok: {tag} refuses format v{version} and leaves the file unchanged")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("generate")
    c = sub.add_parser("check")
    c.add_argument("--bin", required=True, help="squishdb binary of the current build")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        if args.cmd == "generate":
            generate(Path(tmp))
        else:
            check(Path(tmp), args.bin)


if __name__ == "__main__":
    sys.exit(main())
