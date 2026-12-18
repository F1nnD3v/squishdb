// Builds the same table in SQLite through sql.js and returns the vacuumed file size.
// `SQL` is the object that initSqlJs() resolves to.

export function sqliteFileSize(SQL, table, names, types, rows) {
  const db = new SQL.Database();
  try {
    const cols = names.map((n, i) => `"${n}" ${types[i]}`).join(", ");
    db.run(`CREATE TABLE "${table}" (${cols})`);
    const stmt = db.prepare(`INSERT INTO "${table}" VALUES (${names.map(() => "?").join(", ")})`);
    try {
      db.run("BEGIN");
      for (const row of rows) {
        // Cells stay strings. Column affinity stores INTEGER and REAL cells as numbers.
        stmt.run(names.map((_, c) => (row[c] === undefined || row[c] === "" ? null : row[c])));
      }
      db.run("COMMIT");
    } finally {
      stmt.free();
    }
    db.run("VACUUM");
    return db.export().length;
  } finally {
    db.close();
  }
}
