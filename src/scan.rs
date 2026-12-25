//! Page-at-a-time table scan for work that must not hold a whole table in memory.

use std::fs::File;

use crate::storage::{read_pax_page_from_file, PageMeta};
use crate::types::{ColumnType, Error, Result, Row, TableSchema, Value};
use crate::Database;

/// Limit on the estimated decoded size of the pages read ahead by one scan.
pub(crate) const READ_AHEAD_BYTES: usize = 32 << 20;

/// Decoded size of a page in memory, estimated from its metadata. With `needed`, only those
/// columns are decoded.
///
/// shortcut: counts a repeated TEXT value once, because pages store it once. Upgrade when page
/// metadata records the decoded size.
pub(crate) fn decoded_bytes(
    meta: &PageMeta,
    schema: &TableSchema,
    needed: Option<&[bool]>,
) -> usize {
    let row = std::mem::size_of::<Row>() + schema.columns.len() * std::mem::size_of::<Value>();
    let raw = needed.map_or(true, |needed| {
        let wide = |t| matches!(t, ColumnType::Text | ColumnType::Blob);
        schema.columns.iter().zip(needed).any(|(c, &n)| n && wide(c.col_type))
    });
    meta.row_count as usize * row + if raw { meta.raw_pax_len as usize } else { 0 }
}

impl Database {
    /// Calls `visit` with the visible rows of `table`, one stored page at a time, then with the
    /// buffered hot rows in chunks. Row order matches `scan_all`.
    ///
    /// The slice is valid only during the call, and batches are never empty. Workers decode up
    /// to `parallel_workers` pages ahead while their estimated size stays within
    /// 32 MiB, or an eighth of `DbOptions.memory_limit` if that is less. A page above that is
    /// decoded alone, and one above the memory limit is an error. An error from `visit` or from a
    /// page read ends the scan, and no page past the current read-ahead is read.
    pub fn scan_batches(
        &self,
        table: &str,
        mut visit: impl FnMut(&[Row]) -> Result<()>,
    ) -> Result<()> {
        let idx = self
            .find_table_idx(table)
            .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
        let entry = &self.catalog.tables[idx];
        let schema = &entry.schema;
        let path = &self.path;
        let pages: Vec<&PageMeta> = entry
            .pages
            .iter()
            .map(|m| &**m)
            .filter(|m| m.live_rows() > 0)
            .collect();

        let read_ahead = self.memory.share(READ_AHEAD_BYTES);
        let mut held = self.memory.hold();

        let mut rest = &pages[..];
        while !rest.is_empty() {
            let mut bytes = 0;
            let fits = rest
                .iter()
                .take(self.pool.worker_count())
                .take_while(|m| {
                    bytes += decoded_bytes(m, schema, None);
                    bytes <= read_ahead
                })
                .count();
            let (window, tail) = rest.split_at(fits.max(1));
            rest = tail;
            held.set(&format!("Reading a page of '{}'", schema.name), || {
                window.iter().map(|m| decoded_bytes(m, schema, None)).sum()
            })?;
            let decoded = self.pool.execute_indexed(window, |_, meta| -> Result<Vec<Row>> {
                let mut rows = read_pax_page_from_file(&mut File::open(path)?, schema, meta, None)?;
                let mut slot = 0;
                rows.retain(|_| {
                    slot += 1;
                    !meta.is_deleted(slot - 1)
                });
                Ok(rows)
            });
            for rows in decoded {
                visit(&rows?)?;
            }
        }
        if let Some(hot) = self.hot_buffers.get(&schema.name.to_ascii_lowercase()) {
            for rows in hot.chunks() {
                visit(rows)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DbOptions;

    #[test]
    fn batches_follow_pages_and_an_error_ends_the_scan() {
        let path = std::env::temp_dir().join(format!("squishdb_scan_{}.sqdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let opts = DbOptions {
            page_rows: 4,
            parallel_workers: 3,
            ..DbOptions::default()
        };
        let mut db = Database::open_with_options(&path, opts).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY);").unwrap();
        db.scan_batches("t", |_| panic!("empty table")).unwrap();
        db.bulk_insert("t", (0..18).map(|i| vec![Value::Integer(i)]).collect())
            .unwrap();
        // Page 1 (ids 4 to 7) loses every row, page 2 loses id 9. Ids 16 to 19 are hot rows.
        db.execute("DELETE FROM t WHERE id BETWEEN 4 AND 7 OR id = 9; INSERT INTO t VALUES (18), (19);")
            .unwrap();

        let mut batches = Vec::new();
        db.scan_batches("T", |rows| {
            batches.push(rows.iter().map(|r| r.rowid).collect::<Vec<_>>());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            batches,
            [vec![0, 1, 2, 3], vec![8, 10, 11], vec![12, 13, 14, 15], vec![16, 17, 18, 19]]
        );

        let mut calls = 0;
        let res = db.scan_batches("t", |_| {
            calls += 1;
            if calls == 2 { Err(Error::Sql("stop".into())) } else { Ok(()) }
        });
        assert!(matches!(res, Err(Error::Sql(_))));
        assert_eq!(calls, 2);
        assert!(db.scan_batches("missing", |_| Ok(())).is_err());

        // More hot rows than one chunk holds.
        db.execute("CREATE TABLE h (id INTEGER PRIMARY KEY);").unwrap();
        db.hot_buffers.insert(
            "h".into(),
            (0..150)
                .map(|i| Row { rowid: i, values: vec![Value::Integer(i)] })
                .collect::<Vec<_>>()
                .into(),
        );
        let mut hot = Vec::new();
        let mut calls = 0;
        db.scan_batches("h", |rows| {
            calls += 1;
            hot.extend(rows.iter().map(|r| r.rowid));
            Ok(())
        })
        .unwrap();
        assert!(calls > 1);
        assert_eq!(hot, (0..150).collect::<Vec<_>>());

        drop(db);
        for suffix in ["", "-wal", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
        }
    }
}
