#!/usr/bin/env bash
# Runs the README quick start commands against one squishdb binary in a clean temporary directory.
# Usage:
#   bash scripts/quickstart_smoke.sh <squishdb-binary>           Every marked block
#   bash scripts/quickstart_smoke.sh <squishdb-binary> released  Only blocks marked "smoke: released"
#
# A block is the ```bash fence after a `<!-- smoke: released -->` or `<!-- smoke: main -->` line.
set -euo pipefail

BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
SCOPE="${2:-all}"
README="$(cd "$(dirname "$0")/.." && pwd)/README.md"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

fail() {
  echo "quick start smoke test failed: $1" >&2
  exit 1
}

block() {
  tr -d '\r' < "$README" | awk -v marker="<!-- smoke: $1 -->" '
    $0 == marker { found = 1; next }
    found && /^```bash$/ { copy = 1; next }
    copy && /^```$/ { found = 0; copy = 0 }
    copy'
}

mkdir -p "$WORK/bin" "$WORK/shim" "$WORK/run/target/release"
cp "$BIN" "$WORK/bin/"
cp "$BIN" "$WORK/run/target/release/"
cd "$WORK/run"

python3 - <<'PY'
import sqlite3

con = sqlite3.connect("legacy.sqlite")
con.execute("CREATE TABLE readings (id INTEGER PRIMARY KEY, device_id INTEGER, ts INTEGER)")
con.executemany("INSERT INTO readings VALUES (?, ?, ?)", [(1, 1, 60), (2, 1, 120), (3, 2, 60)])
con.commit()
con.close()
PY

run_block() {
  block "$1" > "$WORK/$1.sh"
  [ -s "$WORK/$1.sh" ] || fail "README.md has no block marked 'smoke: $1'"
  # The REPL reads end-of-file from /dev/null and exits.
  PATH="$2:$PATH" bash -euxo pipefail "$WORK/$1.sh" < /dev/null || fail "a '$1' command exited with an error"
}

# Older CLIs open an unknown subcommand as a database file and exit 0, so check contents too.
expect() {
  "$BIN" "$1" -c "$2" | tr -d '\r' | grep -qx "$3" || fail "$1 does not contain the expected rows"
}

run_block released "$WORK/bin"
expect sensors.sqdb "SELECT id, device_id, ts, temp FROM readings;" "2 | 1 | 1700000060 | 21.7"
expect migrated.sqdb "SELECT COUNT(*) FROM readings;" "3"

if [ "$SCOPE" != released ]; then
  # Development examples must name ./target/release/squishdb, not whatever is on PATH.
  printf '#!/bin/sh\necho "squishdb came from PATH" >&2\nexit 1\n' > "$WORK/shim/squishdb"
  chmod +x "$WORK/shim/squishdb"
  run_block main "$WORK/shim"
  cmp ticks.csv ticks-copy.csv || fail "import and export did not reproduce ticks.csv"
  cmp fills.tsv fills-copy.tsv || fail "import and export did not reproduce fills.tsv"
fi

echo "quick start smoke test passed ($SCOPE): $("$BIN" --version)"
