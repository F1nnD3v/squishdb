// CSV parsing and column type inference for the demo.
// shortcut: parses in JavaScript and loads rows through the C ABI batch path,
// switch to the engine's own CSV reader once squishdb has one.

/** Parses RFC 4180 CSV (quoted fields, "" escapes, CRLF or LF). Returns rows of strings. */
export function parseCSV(text, delimiter = ",") {
  const rows = [];
  let row = [];
  let field = "";
  let i = 0;
  let quoted = false;
  let fieldQuoted = false;
  if (text.charCodeAt(0) === 0xfeff) i = 1; // byte order mark
  const n = text.length;
  while (i < n) {
    const ch = text[i];
    if (quoted) {
      if (ch === '"') {
        if (text[i + 1] === '"') {
          field += '"';
          i += 2;
          continue;
        }
        quoted = false;
        i++;
        continue;
      }
      field += ch;
      i++;
      continue;
    }
    if (ch === '"' && field === "" && !fieldQuoted) {
      quoted = true;
      fieldQuoted = true;
      i++;
    } else if (ch === delimiter) {
      row.push(field);
      field = "";
      fieldQuoted = false;
      i++;
    } else if (ch === "\n" || ch === "\r") {
      row.push(field);
      if (!(row.length === 1 && row[0] === "" && !fieldQuoted)) rows.push(row);
      row = [];
      field = "";
      fieldQuoted = false;
      i += ch === "\r" && text[i + 1] === "\n" ? 2 : 1;
    } else {
      field += ch;
      i++;
    }
  }
  if (quoted) throw new Error("CSV ends inside a quoted field");
  if (field !== "" || fieldQuoted || row.length > 0) {
    row.push(field);
    rows.push(row);
  }
  return rows;
}

/** Picks the delimiter that splits the first row into the most fields. */
export function sniffDelimiter(text) {
  const start = text.charCodeAt(0) === 0xfeff ? 1 : 0;
  let best = ",";
  let bestCount = 0;
  for (const d of [",", ";", "\t", "|"]) {
    let count = 0;
    let quoted = false;
    let atFieldStart = true;
    for (let i = start; i < text.length; i++) {
      const ch = text[i];
      if (quoted) {
        if (ch === '"') {
          if (text[i + 1] === '"') i++;
          else quoted = false;
        }
        continue;
      }
      if (ch === '"' && atFieldStart) {
        quoted = true;
        atFieldStart = false;
      } else if (ch === d) {
        count++;
        atFieldStart = true;
      } else if (ch === "\n" || ch === "\r") {
        break;
      } else {
        atFieldStart = false;
      }
    }
    if (count > bestCount) {
      best = d;
      bestCount = count;
    }
  }
  return best;
}

const INT_RE = /^[+-]?\d+$/;
const LEADING_ZERO_INT_RE = /^[+-]?0\d/;
const REAL_RE = /^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?$/;
const I64_MIN = -(2n ** 63n);
const I64_MAX = 2n ** 63n - 1n;

function isInt(s) {
  // Keep leading-zero codes such as "007" or zip codes as text.
  if (!INT_RE.test(s) || LEADING_ZERO_INT_RE.test(s)) return false;
  const v = BigInt(s);
  return v >= I64_MIN && v <= I64_MAX;
}

function isReal(s) {
  // Reject integer literals that failed isInt (leading zeros or out-of-range
  // i64 values) so they stay TEXT instead of falling through to REAL.
  if (INT_RE.test(s)) return isInt(s);
  return REAL_RE.test(s) && Number.isFinite(Number(s));
}

/** Returns "INTEGER", "REAL", or "TEXT" per column. Empty cells do not vote. */
export function inferTypes(rows, width) {
  const types = [];
  for (let c = 0; c < width; c++) {
    let t = "INTEGER";
    let seen = false;
    for (const row of rows) {
      const s = row[c];
      if (s === undefined || s === "") continue;
      seen = true;
      if (t === "INTEGER" && !isInt(s)) {
        t = isReal(s) ? "REAL" : "TEXT";
      } else if (t === "REAL" && !isReal(s)) {
        t = "TEXT";
      }
      if (t === "TEXT") break;
    }
    types.push(seen ? t : "TEXT");
  }
  return types;
}

/** Turns header cells into unique SQL identifiers. */
export function columnNames(header) {
  const used = new Set();
  return header.map((h, i) => {
    let name = h.trim().replace(/[^A-Za-z0-9_]/g, "_").replace(/^(\d)/, "_$1") || `col${i + 1}`;
    let base = name.toLowerCase();
    let k = 2;
    while (used.has(base)) base = `${name.toLowerCase()}_${k++}`;
    used.add(base);
    return base;
  });
}

/** Converts string cells to typed values. Empty cells become null. */
export function typedRows(rows, types) {
  return rows.map((row) =>
    types.map((t, c) => {
      const s = row[c];
      if (s === undefined || s === "") return null;
      if (t === "INTEGER") return BigInt(s);
      if (t === "REAL") return Number(s);
      return s;
    }),
  );
}
