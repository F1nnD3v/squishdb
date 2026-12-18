// Node smoke test for the wasm build. Run after build.sh:
//   node demo/wasm/test.mjs
import { readFile } from "node:fs/promises";
import assert from "node:assert/strict";
import { loadSquishDB, MemFS } from "./squishdb.js";
import { parseCSV, inferTypes, columnNames, typedRows, sniffDelimiter } from "./csv.js";

const wasm = await readFile(new URL("./squishdb.wasm", import.meta.url));
const engine = await loadSquishDB(wasm);
assert.match(engine.version, /^\d+\.\d+\.\d+/);

// CSV parsing and type inference edge cases.
assert.deepEqual(parseCSV('a,b\r\n"x,1","say ""hi"""\n\n3,\n'), [["a", "b"], ["x,1", 'say "hi"'], ["3", ""]]);
assert.deepEqual(parseCSV('a\n""\nb\n'), [["a"], [""], ["b"]]);
assert.deepEqual(parseCSV('a\n""'), [["a"], [""]]);
assert.equal(sniffDelimiter("a;b;c\n1;2;3"), ";");
assert.equal(sniffDelimiter('"a;b;c",d\n1,2'), ",");
assert.deepEqual(inferTypes([["1", "1.5", "007", ""], ["-2", "3", "x", ""]], 4), ["INTEGER", "REAL", "TEXT", "TEXT"]);
assert.deepEqual(inferTypes([["007"], ["02138"]], 1), ["TEXT"]);
assert.deepEqual(inferTypes([["1.5"], ["007"]], 1), ["TEXT"]);
assert.deepEqual(inferTypes([["12345678901234567890"]], 1), ["TEXT"]);
assert.deepEqual(inferTypes([["1.5"], ["12345678901234567890"]], 1), ["TEXT"]);
assert.deepEqual(inferTypes([["1e999"]], 1), ["TEXT"]);
assert.deepEqual(inferTypes([["0.5"], ["-0.5"], ["0"]], 1), ["REAL"]);
assert.deepEqual(columnNames(["Id", "id", "2nd col", ""]), ["id", "id_2", "_2nd_col", "col4"]);
assert.throws(() => parseCSV('a\n"open'), /quoted field/);

// MemFS path normalization.
const tmpFs = new MemFS();
tmpFs.writeFile("/sample.bin", new Uint8Array([1, 2, 3]));
assert.equal(tmpFs.size("sample.bin"), 3);
assert.equal(tmpFs.size("./sample.bin"), 3);
assert.equal(tmpFs.size("/a/../sample.bin"), 3);
assert.deepEqual(tmpFs.readFile("./sample.bin"), new Uint8Array([1, 2, 3]));
tmpFs.remove("/./sample.bin");
assert.equal(tmpFs.readFile("sample.bin"), null);
assert.equal(tmpFs.size("/sample.bin"), 0);

// Build a synthetic CSV with sensor-style rows.
const lines = ["ts,device,temp,status,note"];
for (let i = 0; i < 20000; i++) {
  const note = i % 1000 === 0 ? `"reset, code ${i}"` : "";
  lines.push(`${1700000000 + i * 10},dev-${i % 16},${(20 + Math.sin(i / 50) * 3).toFixed(2)},${i % 97 === 0 ? "warn" : "ok"},${note}`);
}
const csv = lines.join("\n");
const [header, ...body] = parseCSV(csv, sniffDelimiter(csv));
const types = inferTypes(body, header.length);
assert.deepEqual(types, ["INTEGER", "TEXT", "REAL", "TEXT", "TEXT"]);
const names = columnNames(header);

let db = engine.open("/demo.sqdb");
db.exec(`CREATE TABLE readings (${names.map((n, i) => `"${n}" ${types[i]}`).join(", ")})`);
// Load in chunks, the way the page does for large files.
for (let i = 0; i < body.length; i += 5000) {
  assert.equal(db.bulkInsert("readings", types, typedRows(body.slice(i, i + 5000), types)), 5000);
}
db.checkpoint();

let [res] = db.exec("SELECT COUNT(*), MIN(ts), MAX(ts) FROM readings");
assert.deepEqual(res.rows[0], [20000, 1700000000, 1700000000 + 19999 * 10]);
[res] = db.exec("SELECT note FROM readings WHERE ts = 1700010000");
assert.deepEqual(res.rows, [["reset, code 1000"]]);
[res] = db.exec("SELECT device, COUNT(*) FROM readings WHERE status = 'warn' GROUP BY device ORDER BY device LIMIT 2");
assert.equal(res.columns.length, 2);

// A second writer on the same path (including aliases) must fail with Busy, not corrupt the file.
assert.throws(() => engine.open("/demo.sqdb"), (e) => e.code === 6);
assert.throws(() => engine.open("demo.sqdb"), (e) => e.code === 6);
assert.throws(() => engine.open("./demo.sqdb"), (e) => e.code === 6);

// Reopen from the in-memory file and read the same data back.
db.close();
db = engine.open("/demo.sqdb");
[res] = db.exec("SELECT COUNT(*) FROM readings WHERE device = 'dev-3'");
assert.equal(res.rows[0][0], 1250);
db.exec("INSERT INTO readings VALUES (1, 'dev-x', 1.5, 'ok', NULL)");
[res] = db.exec("SELECT COUNT(*) FROM readings");
assert.equal(res.rows[0][0], 20001);
db.close();

// SQL errors come back as exceptions with the engine message.
db = engine.open("/demo.sqdb");
assert.throws(() => db.exec("SELEC nope"), (e) => e.code === 3 && e.message.length > 0);
db.close();

const dbBytes = engine.fs.list().filter((f) => f.name.startsWith("demo.sqdb")).reduce((s, f) => s + f.size, 0);
assert.ok(dbBytes > 0 && dbBytes < csv.length, `db ${dbBytes} B should be smaller than csv ${csv.length} B`);
console.log(`ok: squishdb ${engine.version} wasm, csv ${csv.length} B -> sqdb files ${dbBytes} B`);
for (const f of engine.fs.list()) console.log(`  ${f.name}\t${f.size}`);
