//! CSV import into and export out of SquishDB tables (RFC 4180, pure `std`).
//!
//! Import reads the file twice. Pass 1 checks every record and, when the target table does not
//! exist yet, infers one column type per CSV column. Pass 2 converts records and loads them with
//! `bulk_insert` in batches. Malformed CSV therefore fails before any row is written.
//!
//! Field rules:
//! - An empty unquoted field is NULL. A quoted empty field (`""`) is an empty string.
//! - BLOB values use the `\x` hex form (`\xdeadbeef`), the same form `export_csv` writes.
//! - A leading UTF-8 byte order mark is skipped.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use crate::export_file::export_to_file;
use crate::memory::{values_bytes, LOAD_BATCH_BYTES};
use crate::types::{ColumnDef, ColumnType, Error, Result, Value};
use crate::Database;

/// Largest single CSV field accepted on import.
pub const MAX_CSV_FIELD_BYTES: usize = 256 * 1024 * 1024;
/// Largest number of columns accepted on import.
pub const MAX_CSV_COLUMNS: usize = 65_536;

const IMPORT_BATCH_ROWS: usize = 4096;

#[derive(Debug, Clone)]
pub struct CsvOptions {
    /// Field separator. Must be ASCII and must not be `"`, CR or LF.
    pub delimiter: u8,
    /// Treat the first record as column names.
    pub has_header: bool,
    /// `CLUSTER BY` columns used when import creates the table. Ignored for existing tables.
    pub cluster_by: Vec<String>,
}

impl Default for CsvOptions {
    fn default() -> Self {
        CsvOptions {
            delimiter: b',',
            has_header: true,
            cluster_by: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImportReport {
    pub rows: u64,
    /// True if the import created the table.
    pub created_table: bool,
    /// Final column layout of the target table.
    pub columns: Vec<ColumnDef>,
}

/// One parsed field. `quoted` separates `""` (empty text) from an empty field (NULL).
struct Field {
    text: String,
    quoted: bool,
}

/// Streaming RFC 4180 record reader over any `BufRead`.
struct CsvReader<R: BufRead> {
    input: R,
    delimiter: u8,
    line: u64,
    started: bool,
}

impl<R: BufRead> CsvReader<R> {
    fn new(input: R, delimiter: u8) -> Self {
        CsvReader {
            input,
            delimiter,
            line: 1,
            started: false,
        }
    }

    fn peek(&mut self) -> Result<Option<u8>> {
        let buf = self.input.fill_buf()?;
        Ok(buf.first().copied())
    }

    fn bump(&mut self) {
        self.input.consume(1);
    }

    fn skip_bom(&mut self) -> Result<()> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        let buf = self.input.fill_buf()?;
        if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
            self.input.consume(3);
        }
        Ok(())
    }

    /// Reads the next record. Returns `(start_line, fields)`, or `None` at end of input.
    fn next_record(&mut self) -> Result<Option<(u64, Vec<Field>)>> {
        self.skip_bom()?;
        if self.peek()?.is_none() {
            return Ok(None);
        }

        let start_line = self.line;
        let mut fields: Vec<Field> = Vec::new();
        loop {
            let field = self.read_field(start_line)?;
            fields.push(field);
            if fields.len() > MAX_CSV_COLUMNS {
                return Err(Error::InvalidData(format!(
                    "CSV line {}: more than {} columns",
                    start_line, MAX_CSV_COLUMNS
                )));
            }
            match self.peek()? {
                Some(b) if b == self.delimiter => self.bump(),
                Some(b'\n') => {
                    self.bump();
                    self.line += 1;
                    return Ok(Some((start_line, fields)));
                }
                Some(b'\r') => {
                    self.bump();
                    if self.peek()? == Some(b'\n') {
                        self.bump();
                    }
                    self.line += 1;
                    return Ok(Some((start_line, fields)));
                }
                None => return Ok(Some((start_line, fields))),
                Some(_) => unreachable!("read_field stops only at a delimiter or line end"),
            }
        }
    }

    fn read_field(&mut self, record_line: u64) -> Result<Field> {
        let mut bytes: Vec<u8> = Vec::new();
        let quoted = self.peek()? == Some(b'"');
        if quoted {
            self.bump();
            loop {
                match self.peek()? {
                    None => {
                        return Err(Error::InvalidData(format!(
                            "CSV line {}: unterminated quoted field",
                            record_line
                        )))
                    }
                    Some(b'"') => {
                        self.bump();
                        if self.peek()? == Some(b'"') {
                            self.bump();
                            bytes.push(b'"');
                        } else {
                            break;
                        }
                    }
                    Some(b) => {
                        if b == b'\n' {
                            self.line += 1;
                        }
                        self.bump();
                        bytes.push(b);
                    }
                }
                if bytes.len() > MAX_CSV_FIELD_BYTES {
                    return Err(field_too_large(record_line));
                }
            }
            match self.peek()? {
                None | Some(b'\n') | Some(b'\r') => {}
                Some(b) if b == self.delimiter => {}
                Some(_) => {
                    return Err(Error::InvalidData(format!(
                        "CSV line {}: unexpected character after closing quote",
                        self.line
                    )))
                }
            }
        } else {
            loop {
                match self.peek()? {
                    None | Some(b'\n') | Some(b'\r') => break,
                    Some(b) if b == self.delimiter => break,
                    Some(b) => {
                        self.bump();
                        bytes.push(b);
                    }
                }
                if bytes.len() > MAX_CSV_FIELD_BYTES {
                    return Err(field_too_large(record_line));
                }
            }
        }
        let text = String::from_utf8(bytes).map_err(|_| {
            Error::InvalidData(format!(
                "CSV line {}: field is not valid UTF-8",
                record_line
            ))
        })?;
        Ok(Field { text, quoted })
    }
}

fn field_too_large(line: u64) -> Error {
    Error::InvalidData(format!(
        "CSV line {}: field larger than {} bytes",
        line, MAX_CSV_FIELD_BYTES
    ))
}

fn is_null_field(f: &Field) -> bool {
    !f.quoted && f.text.is_empty()
}

/// Accepts only the canonical decimal form so values like `007` or `+5` stay TEXT on inference.
fn parse_canonical_i64(s: &str) -> Option<i64> {
    let v = s.parse::<i64>().ok()?;
    if v.to_string() == s {
        Some(v)
    } else {
        None
    }
}

/// Accepts decimal and exponent forms plus the `NaN`, `inf` and `-inf` spellings that
/// `export_csv` writes. Words such as `nan` or `Infinity` stay TEXT.
fn parse_real(s: &str) -> Option<f64> {
    match s {
        "NaN" => return Some(f64::NAN),
        "inf" => return Some(f64::INFINITY),
        "-inf" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let first = *s.as_bytes().first()?;
    if !(first.is_ascii_digit() || first == b'-' || first == b'+' || first == b'.') {
        return None;
    }
    let v = s.parse::<f64>().ok()?;
    if v.is_finite() {
        Some(v)
    } else {
        None
    }
}

/// True for zero-padded numbers such as `007` or `-01.5`. Inference keeps these as TEXT
/// because codes like ZIP codes lose their padding as numbers.
fn has_leading_zero(s: &str) -> bool {
    let digits = s.strip_prefix(['-', '+']).unwrap_or(s).as_bytes();
    digits.len() > 1 && digits[0] == b'0' && digits[1].is_ascii_digit()
}

fn parse_blob(s: &str) -> Option<Vec<u8>> {
    let hex = s.strip_prefix("\\x")?;
    if hex.len() % 2 != 0 {
        return None;
    }
    let digits = hex.as_bytes();
    let mut out = Vec::with_capacity(digits.len() / 2);
    for pair in digits.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

fn convert_field(f: Field, ty: ColumnType, line: u64, col: &str) -> Result<Value> {
    if is_null_field(&f) {
        return Ok(Value::Null);
    }
    let bad = |what: &str| {
        Error::InvalidData(format!(
            "CSV line {}: column '{}' expects {}, got '{}'",
            line, col, what, f.text
        ))
    };
    match ty {
        ColumnType::Integer => f
            .text
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| bad("INTEGER")),
        ColumnType::Real => parse_real(&f.text)
            .map(Value::Real)
            .ok_or_else(|| bad("REAL")),
        ColumnType::Text => Ok(Value::Text(f.text)),
        ColumnType::Blob => match parse_blob(&f.text) {
            Some(b) => Ok(Value::Blob(b)),
            None => Ok(Value::Blob(f.text.into_bytes())),
        },
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Inferred {
    Unknown,
    Integer,
    Real,
    Text,
}

impl Inferred {
    fn widen(self, field: &Field) -> Inferred {
        if is_null_field(field) || self == Inferred::Text {
            return self;
        }
        let s = field.text.as_str();
        match self {
            Inferred::Unknown | Inferred::Integer if parse_canonical_i64(s).is_some() => {
                Inferred::Integer
            }
            Inferred::Unknown | Inferred::Integer | Inferred::Real
                if !s.starts_with('+') && !has_leading_zero(s) && parse_real(s).is_some() =>
            {
                Inferred::Real
            }
            _ => Inferred::Text,
        }
    }

    fn column_type(self) -> ColumnType {
        match self {
            Inferred::Integer => ColumnType::Integer,
            Inferred::Real => ColumnType::Real,
            Inferred::Unknown | Inferred::Text => ColumnType::Text,
        }
    }
}

pub(crate) fn validate_table_name(table: &str) -> Result<()> {
    if table.trim().is_empty() {
        return Err(Error::InvalidData("Table name cannot be empty".into()));
    }
    Ok(())
}

fn validate_delimiter(d: u8) -> Result<()> {
    if !d.is_ascii() || d == b'"' || d == b'\r' || d == b'\n' {
        return Err(Error::InvalidData(format!(
            "Invalid CSV delimiter byte 0x{:02x}",
            d
        )));
    }
    Ok(())
}

/// Imports a CSV file into `table`.
///
/// If `table` exists, header names map to its columns (case-insensitive) and table columns
/// missing from the file get their DEFAULT or NULL. Without a header, the file must have one
/// field per table column. If `table` does not exist, import creates it with column names from
/// the header (`c1`, `c2`, ... without one) and infers INTEGER, REAL or TEXT per column.
///
/// An error leaves the database as it was before the call. Inside an active transaction, a
/// successful import commits or rolls back with that transaction.
pub fn import_csv<P: AsRef<Path>>(
    db: &mut Database,
    path: P,
    table: &str,
    opts: &CsvOptions,
) -> Result<ImportReport> {
    validate_table_name(table)?;
    validate_delimiter(opts.delimiter)?;
    let path = path.as_ref();
    let mut file = File::open(path)?;

    let existing = db.table_schema(table).cloned();

    // Pass 1: header, field counts, and type inference or type checks.
    let mut reader = CsvReader::new(BufReader::new(&mut file), opts.delimiter);
    let header: Option<Vec<String>> = if opts.has_header {
        match reader.next_record()? {
            Some((_, fields)) => Some(fields.into_iter().map(|f| f.text).collect()),
            None => {
                return Err(Error::InvalidData(format!(
                    "CSV file '{}' is empty",
                    path.display()
                )))
            }
        }
    } else {
        None
    };

    let mut width: Option<usize> = header.as_ref().map(|h| h.len());
    let mut inferred: Vec<Inferred> = Vec::new();
    let mut data_rows = 0u64;

    // Column mapping for an existing table: CSV index -> table column index.
    let mut mapping: Vec<usize> = Vec::new();
    if let Some(schema) = &existing {
        mapping = match &header {
            Some(names) => map_header(names, &schema.columns, table)?,
            None => (0..schema.columns.len()).collect(),
        };
        width = Some(mapping.len());
    } else if let Some(names) = &header {
        check_new_names(names)?;
    }

    while let Some((line, fields)) = reader.next_record()? {
        let w = *width.get_or_insert(fields.len());
        if fields.len() != w {
            return Err(Error::InvalidData(format!(
                "CSV line {}: expected {} fields, found {}",
                line,
                w,
                fields.len()
            )));
        }
        match &existing {
            Some(schema) => {
                for (csv_i, f) in fields.into_iter().enumerate() {
                    let col = &schema.columns[mapping[csv_i]];
                    convert_field(f, col.col_type, line, &col.name)?;
                }
            }
            None => {
                if inferred.is_empty() {
                    inferred = vec![Inferred::Unknown; w];
                }
                for (slot, f) in inferred.iter_mut().zip(&fields) {
                    *slot = slot.widen(f);
                }
            }
        }
        data_rows += 1;
    }

    let Some(width) = width else {
        return Err(Error::InvalidData(format!(
            "CSV file '{}' is empty",
            path.display()
        )));
    };
    drop(reader);

    let created_table = existing.is_none();
    let (target_cols, defaults): (Vec<ColumnDef>, Vec<Value>) = match &existing {
        Some(schema) => (
            schema.columns.clone(),
            schema
                .columns
                .iter()
                .map(|c| c.default_value.clone().unwrap_or(Value::Null))
                .collect(),
        ),
        None => {
            if inferred.is_empty() {
                inferred = vec![Inferred::Unknown; width];
            }
            let names: Vec<String> = match &header {
                Some(h) => h.clone(),
                None => (1..=width).map(|i| format!("c{}", i)).collect(),
            };
            let cols: Vec<ColumnDef> = names
                .into_iter()
                .zip(&inferred)
                .map(|(name, inf)| ColumnDef {
                    name,
                    col_type: inf.column_type(),
                    primary_key: false,
                    not_null: false,
                    unique: false,
                    default_value: None,
                })
                .collect();
            mapping = (0..cols.len()).collect();
            let defaults = vec![Value::Null; cols.len()];
            (cols, defaults)
        }
    };

    // Pass 2: convert and load.
    let rows = db.import_atomically(|db| {
        if created_table {
            db.create_table_full(
                table,
                target_cols.clone(),
                opts.cluster_by.clone(),
                Vec::new(),
                Vec::new(),
            )?;
        }
        file.seek(SeekFrom::Start(0))?;
        let mut reader = CsvReader::new(BufReader::new(&mut file), opts.delimiter);
        if opts.has_header && reader.next_record()?.is_none() {
            return Err(Error::InvalidData(format!(
                "CSV file '{}' changed during import",
                path.display()
            )));
        }
        let mut batch: Vec<Vec<Value>> = Vec::with_capacity(IMPORT_BATCH_ROWS);
        let mut loaded = 0u64;
        let max_bytes = db.memory().share(LOAD_BATCH_BYTES);
        let mut batch_bytes = 0;
        while let Some((line, fields)) = reader.next_record()? {
            if fields.len() != mapping.len() {
                return Err(Error::InvalidData(format!(
                    "CSV line {}: expected {} fields, found {} (file changed during import)",
                    line,
                    mapping.len(),
                    fields.len()
                )));
            }
            let mut row = defaults.clone();
            for (csv_i, f) in fields.into_iter().enumerate() {
                let ci = mapping[csv_i];
                let col = &target_cols[ci];
                row[ci] = convert_field(f, col.col_type, line, &col.name)?;
            }
            batch_bytes += values_bytes(&row);
            batch.push(row);
            if batch.len() >= IMPORT_BATCH_ROWS || batch_bytes >= max_bytes {
                batch_bytes = 0;
                loaded += db.bulk_insert(table, std::mem::take(&mut batch))? as u64;
            }
        }
        if !batch.is_empty() {
            loaded += db.bulk_insert(table, batch)? as u64;
        }
        if loaded != data_rows {
            return Err(Error::InvalidData(format!(
                "CSV row count changed during import (pass 1 saw {}, pass 2 loaded {})",
                data_rows, loaded
            )));
        }
        Ok(loaded)
    })?;

    Ok(ImportReport {
        rows,
        created_table,
        columns: target_cols,
    })
}

fn check_new_names(names: &[String]) -> Result<()> {
    for (i, n) in names.iter().enumerate() {
        if n.trim().is_empty() {
            return Err(Error::InvalidData(format!(
                "CSV header column {} has an empty name",
                i + 1
            )));
        }
        if names[..i].iter().any(|p| p.eq_ignore_ascii_case(n)) {
            return Err(Error::InvalidData(format!(
                "CSV header repeats column '{}'",
                n
            )));
        }
    }
    Ok(())
}

fn map_header(names: &[String], cols: &[ColumnDef], table: &str) -> Result<Vec<usize>> {
    check_new_names(names)?;
    names
        .iter()
        .map(|n| {
            cols.iter()
                .position(|c| c.name.eq_ignore_ascii_case(n))
                .ok_or_else(|| {
                    Error::Schema(format!(
                        "CSV column '{}' does not exist in table '{}'",
                        n, table
                    ))
                })
        })
        .collect()
}

fn needs_quotes(s: &str, delimiter: u8) -> bool {
    s.is_empty()
        || s.bytes()
            .any(|b| b == delimiter || b == b'"' || b == b'\r' || b == b'\n')
}

fn write_field<W: Write>(out: &mut W, v: &Value, delimiter: u8) -> Result<()> {
    match v {
        Value::Null => {}
        Value::Integer(i) => write!(out, "{}", i)?,
        // `{:?}` is the shortest form that parses back to the same bits and keeps `1.0`
        // distinct from the integer `1`.
        Value::Real(f) => write!(out, "{:?}", f)?,
        Value::Text(s) => write_text(out, s, delimiter)?,
        Value::Blob(b) => {
            out.write_all(b"\\x")?;
            for byte in b {
                write!(out, "{:02x}", byte)?;
            }
        }
    }
    Ok(())
}

fn write_text<W: Write>(out: &mut W, s: &str, delimiter: u8) -> Result<()> {
    if needs_quotes(s, delimiter) {
        out.write_all(b"\"")?;
        out.write_all(s.replace('"', "\"\"").as_bytes())?;
        out.write_all(b"\"")?;
    } else {
        out.write_all(s.as_bytes())?;
    }
    Ok(())
}

/// Writes every row of `table` as CSV with a header line. Returns the number of rows written.
///
/// A file written here imports back into the same table without loss. Import into a new
/// table re-infers types, so a TEXT column that holds only digits comes back as INTEGER.
/// Create the table first to keep its declared types.
///
/// Memory use does not grow with the table. The scan holds decoded pages up to an estimated
/// 32 MiB, or a single page if that page alone is larger, and quoting copies one TEXT value.
///
/// An error can leave partial output in `out`. The caller owns `out` and must discard it.
/// [`export_csv_file`] does this for file paths.
pub fn export_csv<W: Write>(
    db: &mut Database,
    table: &str,
    out: W,
    opts: &CsvOptions,
) -> Result<u64> {
    validate_delimiter(opts.delimiter)?;
    let schema = db
        .table_schema(table)
        .cloned()
        .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
    let mut out = BufWriter::new(out);
    let sep = [opts.delimiter];

    if opts.has_header {
        for (i, c) in schema.columns.iter().enumerate() {
            if i > 0 {
                out.write_all(&sep)?;
            }
            write_text(&mut out, &c.name, opts.delimiter)?;
        }
        out.write_all(b"\n")?;
    }
    let mut count = 0u64;
    db.scan_batches(table, |rows| {
        for row in rows {
            for (i, v) in row.values.iter().enumerate() {
                if i > 0 {
                    out.write_all(&sep)?;
                }
                write_field(&mut out, v, opts.delimiter)?;
            }
            out.write_all(b"\n")?;
        }
        count += rows.len() as u64;
        Ok(())
    })?;
    out.flush()?;
    Ok(count)
}

/// Writes `table` as CSV to `path`. The export goes to a temporary file in the same directory
/// and replaces `path` when it is complete, so an error keeps the previous file.
///
/// Fails if `path` is the open database, one of its sidecars, or a link to them. A pipe or
/// device gets the bytes directly.
pub fn export_csv_file<P: AsRef<Path>>(
    db: &mut Database,
    table: &str,
    path: P,
    opts: &CsvOptions,
) -> Result<u64> {
    validate_delimiter(opts.delimiter)?;
    if db.table_schema(table).is_none() {
        return Err(Error::Schema(format!("No such table: '{}'", table)));
    }
    export_to_file(db, path.as_ref(), |db, file| export_csv(db, table, file, opts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn records(input: &str) -> Result<Vec<Vec<(String, bool)>>> {
        let mut r = CsvReader::new(input.as_bytes(), b',');
        let mut out = Vec::new();
        while let Some((_, fields)) = r.next_record()? {
            out.push(fields.into_iter().map(|f| (f.text, f.quoted)).collect());
        }
        Ok(out)
    }

    #[test]
    fn parses_quotes_crlf_and_embedded_newlines() {
        let recs = records("a,\"b,\"\"c\"\"\"\r\n\"line1\nline2\",\r\n").unwrap();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0][1].0, "b,\"c\"");
        assert_eq!(recs[1][0].0, "line1\nline2");
        assert_eq!(recs[1][1], (String::new(), false));
    }

    #[test]
    fn rejects_unterminated_and_trailing_garbage() {
        assert!(records("\"abc").is_err());
        assert!(records("\"abc\"x,1").is_err());
    }

    #[test]
    fn skips_bom_and_keeps_blank_lines() {
        let recs = records("\u{feff}x\n\n\ny\n").unwrap();
        assert_eq!(
            recs,
            vec![
                vec![("x".into(), false)],
                vec![(String::new(), false)],
                vec![(String::new(), false)],
                vec![("y".into(), false)],
            ]
        );
    }

    #[test]
    fn canonical_integers_only() {
        assert_eq!(parse_canonical_i64("42"), Some(42));
        assert_eq!(parse_canonical_i64("-7"), Some(-7));
        assert_eq!(parse_canonical_i64("007"), None);
        assert_eq!(parse_canonical_i64("+5"), None);
        assert_eq!(parse_real("nan"), None);
        assert_eq!(parse_real("Infinity"), None);
        assert!(parse_real("NaN").unwrap().is_nan());
        assert_eq!(parse_real("1e3"), Some(1000.0));
        assert!(has_leading_zero("01234"));
        assert!(has_leading_zero("-007.5"));
        assert!(!has_leading_zero("0.5"));
        assert!(!has_leading_zero("0"));
    }

    #[test]
    fn blob_hex_roundtrip() {
        assert_eq!(parse_blob("\\x00ff10"), Some(vec![0, 255, 16]));
        assert_eq!(parse_blob("\\x0"), None);
        assert_eq!(parse_blob("\\xzz"), None);
    }
}
