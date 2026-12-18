import { loadSquishDB } from "./squishdb.js";
import { parseCSV, sniffDelimiter, inferTypes, columnNames, typedRows } from "./csv.js";
import { sqliteFileSize } from "./sqlite.js";

// sql.js 1.17.0 from npm, served by jsDelivr. Only loaded when the SQLite comparison runs.
const SQLJS_BASE = "https://cdn.jsdelivr.net/npm/sql.js@1.17.0/dist/";
const SQLJS_SRI = "sha384-o9sSRwR4Uvda2Zu4YdRBgsSybZmTPOsq8vagmU5DPs+UOjuqhOnaUwUfH0sTimHM";
const DB_PATH = "/demo.sqdb";
const TABLE = "data";
const CHUNK_ROWS = 50000;
const SHOW_ROWS = 200;

const $ = (id) => document.getElementById(id);
const status = (msg) => ($("status").textContent = msg);
const tick = () => new Promise((r) => setTimeout(r, 0));

let engine = null;
let db = null;
let loaded = null; // { name, csvBytes, names, types, body }
let loading = false;

function setLoading(active) {
  loading = active;
  $("file").disabled = active;
  $("sample").disabled = active;
  $("profile").disabled = active;
}

function fmtBytes(n) {
  if (n < 1024) return `${n} B`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KB`;
  return `${(n / 1024 / 1024).toFixed(2)} MB`;
}

async function gzipSize(bytes) {
  if (typeof CompressionStream === "undefined") return null;
  const stream = new Blob([bytes]).stream().pipeThrough(new CompressionStream("gzip"));
  return (await new Response(stream).arrayBuffer()).byteLength;
}

function sampleCSV(rows = 100000) {
  const out = ["ts,device,temp_c,humidity,status"];
  let t = 1735689600;
  for (let i = 0; i < rows; i++) {
    t += 5 + (i % 3);
    const dev = i % 24;
    const temp = (21 + 4 * Math.sin(i / 600 + dev) + (i % 7) * 0.01).toFixed(2);
    const hum = 40 + ((i * 7 + dev) % 25);
    out.push(`${t},sensor-${String(dev).padStart(2, "0")},${temp},${hum},${i % 211 === 0 ? "alarm" : "ok"}`);
  }
  return out.join("\n");
}

function renderBars(items) {
  const max = Math.max(...items.map((i) => i.bytes));
  $("bars").innerHTML = items
    .map(
      (i) => `<div class="bar-row">
        <span class="bar-label">${i.label}</span>
        <span class="bar-track"><span class="bar ${i.cls}" style="width:${Math.max(0.5, (i.bytes / max) * 100)}%"></span></span>
        <span class="bar-value">${fmtBytes(i.bytes)}</span>
      </div>`,
    )
    .join("");
}

function escapeHtml(s) {
  return String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
}

function renderTable(el, columns, rows) {
  const head = columns.map((c) => `<th>${escapeHtml(c)}</th>`).join("");
  const body = rows
    .slice(0, SHOW_ROWS)
    .map((r) => `<tr>${r.map((v) => `<td>${v === null ? '<span class="null">NULL</span>' : escapeHtml(v)}</td>`).join("")}</tr>`)
    .join("");
  const more = rows.length > SHOW_ROWS ? `<p class="note">Showing ${SHOW_ROWS} of ${rows.length} rows.</p>` : "";
  el.innerHTML = `<table><thead><tr>${head}</tr></thead><tbody>${body}</tbody></table>${more}`;
}

const sizes = { csv: 0, gzip: null, sqdb: 0, sqlite: null };

function showSizes() {
  const items = [{ label: "CSV", bytes: sizes.csv, cls: "csv" }];
  if (sizes.gzip !== null) items.push({ label: "CSV gzip", bytes: sizes.gzip, cls: "gzip" });
  if (sizes.sqlite !== null) items.push({ label: "SQLite", bytes: sizes.sqlite, cls: "sqlite" });
  items.push({ label: "SquishDB", bytes: sizes.sqdb, cls: "sqdb" });
  renderBars(items);
  let ratio = `The .sqdb file is ${(sizes.csv / sizes.sqdb).toFixed(1)}x smaller than the CSV`;
  if (sizes.sqlite !== null) ratio += ` and ${(sizes.sqlite / sizes.sqdb).toFixed(1)}x smaller than SQLite`;
  $("ratio").textContent = `${ratio}.`;
}

async function loadCSV(name, textOrFile) {
  if (loading) return;
  setLoading(true);
  try {
    $("results").hidden = true;
    status(`Parsing ${name}...`);
    await tick();
    const text = typeof textOrFile === "string" ? textOrFile : await textOrFile.text();
    const t0 = performance.now();
    const delim = sniffDelimiter(text);
    const rows = parseCSV(text, delim);
    if (rows.length < 2) throw new Error("The CSV needs a header row and at least one data row.");
    const [header, ...body] = rows;
    const names = columnNames(header);
    const types = inferTypes(body, names.length);
    const csvBytes = new TextEncoder().encode(text);

    if (db) {
      db.close();
      db = null;
    }
    for (const f of engine.fs.list()) engine.fs.remove(f.name);
    db = engine.open(DB_PATH, { profile: $("profile").value });
    db.exec(`CREATE TABLE ${TABLE} (${names.map((n, i) => `"${n}" ${types[i]}`).join(", ")})`);
    for (let i = 0; i < body.length; i += CHUNK_ROWS) {
      status(`Loading rows ${i + 1} to ${Math.min(body.length, i + CHUNK_ROWS)} of ${body.length}...`);
      await tick();
      db.bulkInsert(TABLE, types, typedRows(body.slice(i, i + CHUNK_ROWS), types));
    }
    db.checkpoint();
    const ms = performance.now() - t0;

    loaded = { name, names, types, body };
    sizes.csv = csvBytes.length;
    sizes.sqdb = engine.fs.list().filter((f) => f.name.startsWith("demo.sqdb") && !f.name.endsWith(".lock")).reduce((s, f) => s + f.size, 0);
    sizes.sqlite = null;
    sizes.gzip = await gzipSize(csvBytes);
    showSizes();

    $("summary").textContent = `${name}: ${body.length} rows, ${names.length} columns, loaded in ${(ms / 1000).toFixed(2)} s with the ${$("profile").value} profile.`;
    renderTable($("schema"), ["column", "type"], names.map((n, i) => [n, types[i]]));
    $("sql").value = `SELECT * FROM ${TABLE} LIMIT 20`;
    $("results").hidden = false;
    $("sqlite-btn").disabled = false;
    runQuery();
    status("Done. The database lives in this tab's memory. Nothing was uploaded.");
  } finally {
    setLoading(false);
  }
}

function runQuery() {
  try {
    const t0 = performance.now();
    const out = db.exec($("sql").value);
    const ms = performance.now() - t0;
    const last = out[out.length - 1];
    if (!last) $("query-out").innerHTML = "";
    else if (last.kind === "rows") renderTable($("query-out"), last.columns, last.rows);
    else $("query-out").innerHTML = `<p>${escapeHtml(last.kind === "affected" ? `${last.affected} rows affected` : last.message)}</p>`;
    $("query-time").textContent = `${ms.toFixed(1)} ms`;
  } catch (e) {
    $("query-out").innerHTML = `<p class="error">${escapeHtml(e.message)}</p>`;
    $("query-time").textContent = "";
  }
}

function loadScript(src, integrity) {
  return new Promise((resolve, reject) => {
    const s = document.createElement("script");
    s.src = src;
    s.integrity = integrity;
    s.crossOrigin = "anonymous";
    s.onload = resolve;
    s.onerror = () => reject(new Error(`could not load ${src}`));
    document.head.appendChild(s);
  });
}

async function compareSqlite() {
  $("sqlite-btn").disabled = true;
  try {
    status("Loading sql.js (SQLite compiled to WebAssembly)...");
    if (!window.initSqlJs) await loadScript(`${SQLJS_BASE}sql-wasm.js`, SQLJS_SRI);
    const SQL = await window.initSqlJs({ locateFile: (f) => `${SQLJS_BASE}${f}` });
    status("Building the same table in SQLite...");
    await tick();
    sizes.sqlite = sqliteFileSize(SQL, TABLE, loaded.names, loaded.types, loaded.body);
    showSizes();
    status("Done. SQLite size is after VACUUM.");
  } catch (e) {
    status(`SQLite comparison failed: ${e.message}`);
    $("sqlite-btn").disabled = false;
  }
}

function download() {
  db.checkpoint();
  const bytes = engine.fs.readFile("demo.sqdb");
  const a = document.createElement("a");
  a.href = URL.createObjectURL(new Blob([bytes], { type: "application/octet-stream" }));
  a.download = `${(loaded?.name || "data").replace(/\.[^.]+$/, "")}.sqdb`;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 1000);
}

async function guarded(fn) {
  try {
    await fn();
  } catch (e) {
    console.error(e);
    status(`Error: ${e.message}`);
  }
}

async function main() {
  status("Loading squishdb.wasm...");
  engine = await loadSquishDB(new URL("./squishdb.wasm", import.meta.url), {
    log: (stream, line) => (stream === "stderr" ? console.warn : console.log)(line),
  });
  $("version").textContent = `squishdb ${engine.version}`;
  status("Pick a CSV file or use the sample data.");
  $("controls").hidden = false;

  $("file").addEventListener("change", (e) => {
    const f = e.target.files[0];
    if (f) guarded(() => loadCSV(f.name, f));
  });
  const drop = $("drop");
  drop.addEventListener("dragover", (e) => {
    e.preventDefault();
    drop.classList.add("over");
  });
  drop.addEventListener("dragleave", () => drop.classList.remove("over"));
  drop.addEventListener("drop", (e) => {
    e.preventDefault();
    drop.classList.remove("over");
    const f = e.dataTransfer.files[0];
    if (f) guarded(() => loadCSV(f.name, f));
  });
  $("sample").addEventListener("click", () => guarded(() => loadCSV("sample-sensors.csv", sampleCSV())));
  $("run").addEventListener("click", runQuery);
  $("sql").addEventListener("keydown", (e) => {
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) runQuery();
  });
  $("sqlite-btn").addEventListener("click", () => guarded(compareSqlite));
  $("download").addEventListener("click", () => guarded(download));
}

main().catch((e) => status(`Could not start: ${e.message}. Run demo/wasm/build.sh first.`));
