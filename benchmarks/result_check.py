"""
Compares benchmark query results with SQLite and raises ResultMismatch on any difference.

Uses exceptions instead of `assert`, so the checks also run under `python -O`.
"""

import math

from latency import check_series

# Tolerance for floating aggregates. SQLite and SquishDB add floats in different orders.
FLOAT_REL_TOL = 1e-9
FLOAT_ABS_TOL = 1e-6
TOLERANCE_LABEL = f"rel {FLOAT_REL_TOL:g} or abs {FLOAT_ABS_TOL:g}"

# Every dataset in the "clustering" report needs these fields before publication.
ROW_ORDER_FIELDS = (
    "rows",
    "cluster_by",
    "squish_profile",
    "parquet_options",
    "sqlite_bytes",
    *(
        f"{engine}_{order}_{unit}"
        for engine in ("parquet", "squish")
        for order in ("original", "clustered")
        for unit in ("bytes", "ms")
    ),
)


class ResultMismatch(Exception):
    pass


def floats_close(a, b) -> bool:
    return math.isclose(a, b, rel_tol=FLOAT_REL_TOL, abs_tol=FLOAT_ABS_TOL)


def _sort_key(x):
    """Order cells as SQLite does: NULL, numbers, text."""
    return (0, 0) if x is None else (2, x) if isinstance(x, str) else (1, x)


def _index_by_key(query, columns, key, rows, engine):
    k = columns.index(key)
    out = {}
    for row in rows:
        if len(row) != len(columns):
            raise ResultMismatch(f"{query}\n  {engine} row {row!r} does not have columns {columns}")
        if row[k] in out:
            raise ResultMismatch(
                f"{query}\n  {engine} returned duplicate key {key}={row[k]!r}: {out[row[k]]!r} and {row!r}"
            )
        out[row[k]] = row
    return out


def verify_rows(query, columns, key, sqlite_rows, squish_rows, approx=(), engine="SquishDB"):
    """Compare rows by `key` in any order. Columns in `approx` allow the float tolerance.

    Every other column must have the same type and value in both engines."""
    expected = _index_by_key(query, columns, key, sqlite_rows, "SQLite")
    actual = _index_by_key(query, columns, key, squish_rows, engine)
    for k in list(expected) + [k for k in actual if k not in expected]:
        if k not in actual or k not in expected:
            raise ResultMismatch(
                f"{query}\n  key {key}={k!r}: SQLite={expected.get(k, 'no row')!r} "
                f"{engine}={actual.get(k, 'no row')!r}"
            )
        for col, a, b in zip(columns, expected[k], actual[k]):
            same = type(a) is type(b) and (
                a == b or (col in approx and isinstance(a, float) and floats_close(a, b))
            )
            if not same:
                raise ResultMismatch(
                    f"{query}\n  key {key}={k!r} column {col!r}: SQLite={a!r} {engine}={b!r}"
                )


def verify_result(query, columns, sqlite_rows, rows, *, ordered, approx=(), engine="SquishDB"):
    """Compare whole results by position. Without `ordered`, both sides are sorted first, the columns
    in `approx` last, so duplicate rows and any row order are fine."""
    sides = [sqlite_rows, rows]
    if not ordered:
        by = sorted(range(len(columns)), key=lambda c: columns[c] in approx)
        sides = [sorted(side, key=lambda row: [_sort_key(row[c]) for c in by]) for side in sides]
    expected, actual = ([(i, *row) for i, row in enumerate(side)] for side in sides)
    verify_rows(query, ["row", *columns], "row", expected, actual, approx, engine)


def verify_descending(query, columns, column, rows):
    """Check ORDER BY `column` DESC. Tied rows may come in any order, and NULLs sort last."""
    c = columns.index(column)
    for prev, cur in zip(rows, rows[1:]):
        a, b = prev[c], cur[c]
        if b is not None and (a is None or a < b):
            raise ResultMismatch(
                f"{query}\n  ORDER BY {column} DESC violated: {prev!r} came before {cur!r}"
            )


def require_verified(v2):
    """Stop publication of v2_results.json without result verification, a full run, matched row orders,
    or summaries that follow from the raw samples."""
    if v2.get("verified") is not True:
        raise SystemExit("v2_results.json is not from a verified run. Run benchmarks/bench_v2.py again.")
    if v2.get("run", {}).get("mode") != "full":
        raise SystemExit("v2_results.json is not from a full run. Run benchmarks/bench_v2.py without --smoke.")
    check_series(v2, "v2_results.json")
    for name in ("IoT", "JSON Logs", "E-Commerce"):
        case = next((c for c in v2.get("clustering", []) if name in c["label"]), {})
        missing = [f for f in ROW_ORDER_FIELDS if f not in case]
        if missing:
            raise SystemExit(
                f"v2_results.json lacks {', '.join(missing)} for {name}. Run benchmarks/bench_v2.py again."
            )
