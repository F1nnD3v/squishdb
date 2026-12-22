//! Arrow IPC and Parquet import into and export out of SquishDB tables.
//!
//! Built only with the `arrow` feature (Arrow IPC) or the `parquet` feature (both formats).
//!
//! Import type mapping:
//! - Boolean, signed integers, UInt8 to UInt64 become INTEGER. A UInt64 above `i64::MAX` fails.
//! - Float16, Float32 and Float64 become REAL.
//! - Utf8, LargeUtf8 and Utf8View become TEXT. Decimal128 and Decimal256 become TEXT in their
//!   exact decimal form.
//! - Binary, LargeBinary, BinaryView and FixedSizeBinary become BLOB.
//! - Date32, Date64, Time, Timestamp and Duration become INTEGER holding the raw stored count.
//!   The unit and time zone stay in the source file only.
//! - Dictionary arrays use their value type. A Null-typed column creates TEXT on a new table
//!   and loads NULLs into any existing column type.
//! - List, Struct, Map, Union and Interval columns fail with the column name.
//!
//! Export writes INTEGER as Int64, REAL as Float64, TEXT as Utf8 and BLOB as Binary, all nullable.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use arrow_array::builder::{BinaryBuilder, Float64Builder, Int64Builder, StringBuilder};
use arrow_array::cast::AsArray;
use arrow_array::types::*;
use arrow_array::{Array, ArrayRef, RecordBatch};
use arrow_schema::{ArrowError, DataType, Field as ArrowField, Schema, SchemaRef};

use crate::csv_io::ImportReport;
use crate::export_file::export_to_file;
use crate::memory::LOAD_BATCH_BYTES;
use crate::types::{ColumnDef, ColumnType, Error, Result, TableSchema, Value};
use crate::Database;

const EXPORT_BATCH_ROWS: usize = 65_536;
const EXPORT_BATCH_BYTES: usize = 16 << 20;
#[cfg(feature = "parquet")]
const PARQUET_ROW_GROUP_BYTES: usize = 64 << 20;

fn arrow_err(e: ArrowError) -> Error {
    Error::InvalidData(format!("Arrow: {}", e))
}

#[cfg(feature = "parquet")]
fn parquet_err(e: parquet::errors::ParquetError) -> Error {
    Error::InvalidData(format!("Parquet: {}", e))
}

/// SquishDB column type for an Arrow type, or an error naming the column.
fn column_type_for(dt: &DataType, col: &str) -> Result<ColumnType> {
    use arrow_schema::{DataType::*, TimeUnit};
    Ok(match dt {
        Boolean | Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64 => {
            ColumnType::Integer
        }
        Date32
        | Date64
        | Time32(TimeUnit::Second | TimeUnit::Millisecond)
        | Time64(TimeUnit::Microsecond | TimeUnit::Nanosecond)
        | Timestamp(_, _)
        | Duration(_) => ColumnType::Integer,
        Float16 | Float32 | Float64 => ColumnType::Real,
        Null | Utf8 | LargeUtf8 | Utf8View | Decimal128(_, _) | Decimal256(_, _) => {
            ColumnType::Text
        }
        Binary | LargeBinary | BinaryView | FixedSizeBinary(_) => ColumnType::Blob,
        Dictionary(_, value) => column_type_for(value, col)?,
        other => {
            return Err(Error::InvalidData(format!(
                "Column '{}' has unsupported Arrow type {}",
                col, other
            )))
        }
    })
}

fn is_null_type(dt: &DataType) -> bool {
    match dt {
        DataType::Null => true,
        DataType::Dictionary(_, value) => is_null_type(value),
        _ => false,
    }
}

fn ints<T, F>(arr: &dyn Array, f: F) -> Vec<Value>
where
    T: ArrowPrimitiveType,
    F: Fn(T::Native) -> i64,
{
    arr.as_primitive::<T>()
        .iter()
        .map(|v| v.map_or(Value::Null, |x| Value::Integer(f(x))))
        .collect()
}

fn reals<T, F>(arr: &dyn Array, f: F) -> Vec<Value>
where
    T: ArrowPrimitiveType,
    F: Fn(T::Native) -> f64,
{
    arr.as_primitive::<T>()
        .iter()
        .map(|v| v.map_or(Value::Null, |x| Value::Real(f(x))))
        .collect()
}

/// Converts one Arrow column into SquishDB values. The caller checked the type with
/// `column_type_for` first.
fn column_values(arr: &dyn Array, col: &str) -> Result<Vec<Value>> {
    use arrow_schema::{DataType::*, TimeUnit};
    let text = |it: &mut dyn Iterator<Item = Option<&str>>| -> Vec<Value> {
        it.map(|v| v.map_or(Value::Null, |s| Value::Text(s.to_string())))
            .collect()
    };
    let blob = |it: &mut dyn Iterator<Item = Option<&[u8]>>| -> Vec<Value> {
        it.map(|v| v.map_or(Value::Null, |b| Value::Blob(b.to_vec())))
            .collect()
    };
    Ok(match arr.data_type() {
        Null => vec![Value::Null; arr.len()],
        Boolean => arr
            .as_boolean()
            .iter()
            .map(|v| v.map_or(Value::Null, |b| Value::Integer(b as i64)))
            .collect(),
        Int8 => ints::<Int8Type, _>(arr, |x| x as i64),
        Int16 => ints::<Int16Type, _>(arr, |x| x as i64),
        Int32 => ints::<Int32Type, _>(arr, |x| x as i64),
        Int64 => ints::<Int64Type, _>(arr, |x| x),
        UInt8 => ints::<UInt8Type, _>(arr, |x| x as i64),
        UInt16 => ints::<UInt16Type, _>(arr, |x| x as i64),
        UInt32 => ints::<UInt32Type, _>(arr, |x| x as i64),
        UInt64 => {
            let mut out = Vec::with_capacity(arr.len());
            for v in arr.as_primitive::<UInt64Type>().iter() {
                out.push(match v {
                    None => Value::Null,
                    Some(x) => Value::Integer(i64::try_from(x).map_err(|_| {
                        Error::InvalidData(format!(
                            "Column '{}' holds UInt64 value {} above the INTEGER range",
                            col, x
                        ))
                    })?),
                });
            }
            out
        }
        Date32 => ints::<Date32Type, _>(arr, |x| x as i64),
        Date64 => ints::<Date64Type, _>(arr, |x| x),
        Time32(TimeUnit::Second) => ints::<Time32SecondType, _>(arr, |x| x as i64),
        Time32(TimeUnit::Millisecond) => ints::<Time32MillisecondType, _>(arr, |x| x as i64),
        Time64(TimeUnit::Microsecond) => ints::<Time64MicrosecondType, _>(arr, |x| x),
        Time64(TimeUnit::Nanosecond) => ints::<Time64NanosecondType, _>(arr, |x| x),
        Timestamp(TimeUnit::Second, _) => ints::<TimestampSecondType, _>(arr, |x| x),
        Timestamp(TimeUnit::Millisecond, _) => ints::<TimestampMillisecondType, _>(arr, |x| x),
        Timestamp(TimeUnit::Microsecond, _) => ints::<TimestampMicrosecondType, _>(arr, |x| x),
        Timestamp(TimeUnit::Nanosecond, _) => ints::<TimestampNanosecondType, _>(arr, |x| x),
        Duration(TimeUnit::Second) => ints::<DurationSecondType, _>(arr, |x| x),
        Duration(TimeUnit::Millisecond) => ints::<DurationMillisecondType, _>(arr, |x| x),
        Duration(TimeUnit::Microsecond) => ints::<DurationMicrosecondType, _>(arr, |x| x),
        Duration(TimeUnit::Nanosecond) => ints::<DurationNanosecondType, _>(arr, |x| x),
        Float16 => reals::<Float16Type, _>(arr, |x| x.to_f64()),
        Float32 => reals::<Float32Type, _>(arr, |x| x as f64),
        Float64 => reals::<Float64Type, _>(arr, |x| x),
        Utf8 => text(&mut arr.as_string::<i32>().iter()),
        LargeUtf8 => text(&mut arr.as_string::<i64>().iter()),
        Utf8View => text(&mut arr.as_string_view().iter()),
        Binary => blob(&mut arr.as_binary::<i32>().iter()),
        LargeBinary => blob(&mut arr.as_binary::<i64>().iter()),
        BinaryView => blob(&mut arr.as_binary_view().iter()),
        FixedSizeBinary(_) => blob(&mut arr.as_fixed_size_binary().iter()),
        Decimal128(_, _) => {
            let a = arr.as_primitive::<Decimal128Type>();
            (0..a.len())
                .map(|i| {
                    if a.is_null(i) {
                        Value::Null
                    } else {
                        Value::Text(a.value_as_string(i))
                    }
                })
                .collect()
        }
        Decimal256(_, _) => {
            let a = arr.as_primitive::<Decimal256Type>();
            (0..a.len())
                .map(|i| {
                    if a.is_null(i) {
                        Value::Null
                    } else {
                        Value::Text(a.value_as_string(i))
                    }
                })
                .collect()
        }
        Dictionary(_, _) => {
            let dict = arr.as_any_dictionary();
            let values = column_values(dict.values().as_ref(), col)?;
            let keys = dict.normalized_keys();
            keys.iter()
                .enumerate()
                .map(|(i, &k)| {
                    if arr.is_null(i) {
                        Value::Null
                    } else {
                        values.get(k).cloned().unwrap_or(Value::Null)
                    }
                })
                .collect()
        }
        other => {
            return Err(Error::InvalidData(format!(
                "Column '{}' has unsupported Arrow type {}",
                col, other
            )))
        }
    })
}

/// Plan for loading one file schema into one table.
struct LoadPlan {
    /// File column index -> table column index.
    mapping: Vec<usize>,
    defaults: Vec<Value>,
    columns: Vec<ColumnDef>,
    created_table: bool,
}

fn plan_load(
    db: &mut Database,
    table: &str,
    schema: &Schema,
    cluster_by: &[String],
) -> Result<LoadPlan> {
    let mut file_types = Vec::with_capacity(schema.fields().len());
    for (i, f) in schema.fields().iter().enumerate() {
        if f.name().trim().is_empty() {
            return Err(Error::InvalidData(format!(
                "Column {} has an empty name",
                i + 1
            )));
        }
        if schema.fields()[..i]
            .iter()
            .any(|p| p.name().eq_ignore_ascii_case(f.name()))
        {
            return Err(Error::InvalidData(format!(
                "File repeats column '{}'",
                f.name()
            )));
        }
        file_types.push(column_type_for(f.data_type(), f.name())?);
    }
    if file_types.is_empty() {
        return Err(Error::InvalidData("File has no columns".into()));
    }

    if let Some(existing) = db.table_schema(table).cloned() {
        let mut mapping = Vec::with_capacity(file_types.len());
        for (f, ft) in schema.fields().iter().zip(&file_types) {
            let ci = existing.col_index(f.name()).ok_or_else(|| {
                Error::Schema(format!(
                    "Column '{}' does not exist in table '{}'",
                    f.name(),
                    table
                ))
            })?;
            let target = existing.columns[ci].col_type;
            let fits = is_null_type(f.data_type())
                || *ft == target
                || (*ft == ColumnType::Integer && target == ColumnType::Real)
                || (*ft == ColumnType::Text && target == ColumnType::Blob);
            if !fits {
                return Err(Error::Schema(format!(
                    "Column '{}' holds {} data ({}) and cannot load into {} column '{}.{}'",
                    f.name(),
                    ft.as_str(),
                    f.data_type(),
                    target.as_str(),
                    existing.name,
                    existing.columns[ci].name
                )));
            }
            mapping.push(ci);
        }
        return Ok(LoadPlan {
            mapping,
            defaults: existing
                .columns
                .iter()
                .map(|c| c.default_value.clone().unwrap_or(Value::Null))
                .collect(),
            columns: existing.columns,
            created_table: false,
        });
    }

    let columns: Vec<ColumnDef> = schema
        .fields()
        .iter()
        .zip(&file_types)
        .map(|(f, ty)| ColumnDef {
            name: f.name().clone(),
            col_type: *ty,
            primary_key: false,
            not_null: false,
            unique: false,
            default_value: None,
        })
        .collect();
    db.create_table_full(
        table,
        columns.clone(),
        cluster_by.to_vec(),
        Vec::new(),
        Vec::new(),
    )?;
    Ok(LoadPlan {
        mapping: (0..columns.len()).collect(),
        defaults: vec![Value::Null; columns.len()],
        columns,
        created_table: true,
    })
}

fn load_batch(db: &mut Database, table: &str, plan: &LoadPlan, batch: &RecordBatch) -> Result<u64> {
    let n = batch.num_rows();
    if n == 0 {
        return Ok(0);
    }
    let schema = batch.schema();
    let mut rows: Vec<Vec<Value>> = vec![plan.defaults.clone(); n];
    for (fi, arr) in batch.columns().iter().enumerate() {
        let ci = plan.mapping[fi];
        let vals = column_values(arr.as_ref(), schema.field(fi).name())?;
        for (row, v) in rows.iter_mut().zip(vals) {
            row[ci] = v;
        }
    }
    Ok(db.bulk_insert(table, rows)? as u64)
}

/// Rows that take about `max_bytes` if `rows` rows take `bytes`. At least 1.
fn rows_within(max_bytes: usize, bytes: usize, rows: usize) -> usize {
    (max_bytes / (bytes / rows.max(1)).max(1)).max(1)
}

fn load_batches<I>(
    db: &mut Database,
    table: &str,
    schema: SchemaRef,
    batches: I,
    cluster_by: &[String],
) -> Result<ImportReport>
where
    I: Iterator<Item = std::result::Result<RecordBatch, ArrowError>>,
{
    db.import_atomically(|db| {
        let plan = plan_load(db, table, &schema, cluster_by)?;
        let mut rows = 0u64;
        let max_bytes = db.memory().share(LOAD_BATCH_BYTES);
        for b in batches {
            let batch = b.map_err(arrow_err)?;
            let step = rows_within(max_bytes, batch.get_array_memory_size(), batch.num_rows());
            for start in (0..batch.num_rows()).step_by(step) {
                let part = batch.slice(start, step.min(batch.num_rows() - start));
                rows += load_batch(db, table, &plan, &part)?;
            }
        }
        Ok(ImportReport {
            rows,
            created_table: plan.created_table,
            columns: plan.columns,
        })
    })
}

/// Imports an Arrow IPC file (`.arrow`, `.feather` v2) or IPC stream into `table`.
///
/// If `table` exists, file columns map to table columns by name (case-insensitive). Otherwise
/// import creates the table from the file schema. `cluster_by` applies only to a new table.
///
/// An error leaves the database as it was before the call. Inside an active transaction, a
/// successful import commits or rolls back with that transaction.
pub fn import_arrow<P: AsRef<Path>>(
    db: &mut Database,
    path: P,
    table: &str,
    cluster_by: &[String],
) -> Result<ImportReport> {
    crate::csv_io::validate_table_name(table)?;
    let mut file = File::open(path.as_ref())?;
    let mut magic = [0u8; 6];
    let is_file_format = file.read_exact(&mut magic).is_ok() && &magic == b"ARROW1";
    file.seek(SeekFrom::Start(0))?;
    if is_file_format {
        let reader = arrow_ipc::reader::FileReader::try_new(file, None).map_err(arrow_err)?;
        let schema = reader.schema();
        load_batches(db, table, schema, reader, cluster_by)
    } else {
        let reader = arrow_ipc::reader::StreamReader::try_new(std::io::BufReader::new(file), None)
            .map_err(arrow_err)?;
        let schema = reader.schema();
        load_batches(db, table, schema, reader, cluster_by)
    }
}

/// Imports a Parquet file into `table`. Column mapping and errors work as in [`import_arrow`].
#[cfg(feature = "parquet")]
pub fn import_parquet<P: AsRef<Path>>(
    db: &mut Database,
    path: P,
    table: &str,
    cluster_by: &[String],
) -> Result<ImportReport> {
    use arrow_array::RecordBatchReader;
    use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
    crate::csv_io::validate_table_name(table)?;
    let file = File::open(path.as_ref())?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file).map_err(parquet_err)?;
    let max_bytes = db.memory().share(LOAD_BATCH_BYTES);
    let groups = builder.metadata().row_groups().iter();
    let batch_rows = groups
        .map(|g| rows_within(max_bytes, g.total_byte_size() as usize, g.num_rows() as usize))
        .fold(8192, usize::min);
    let reader = builder
        .with_batch_size(batch_rows)
        .build()
        .map_err(parquet_err)?;
    let schema = reader.schema();
    load_batches(db, table, schema, reader, cluster_by)
}

fn arrow_schema_for(schema: &TableSchema) -> SchemaRef {
    let fields: Vec<ArrowField> = schema
        .columns
        .iter()
        .map(|c| {
            let dt = match c.col_type {
                ColumnType::Integer => DataType::Int64,
                ColumnType::Real => DataType::Float64,
                ColumnType::Text => DataType::Utf8,
                ColumnType::Blob => DataType::Binary,
            };
            ArrowField::new(c.name.clone(), dt, true)
        })
        .collect();
    Arc::new(Schema::new(fields))
}

fn mismatch(table: &str, col: &ColumnDef, v: &Value) -> Error {
    Error::Corruption(format!(
        "Table '{}' column '{}' ({}) holds {:?}",
        table,
        col.name,
        col.col_type.as_str(),
        v
    ))
}

enum ColumnBuilder {
    Integer(Int64Builder),
    Real(Float64Builder),
    Text(StringBuilder),
    Blob(BinaryBuilder),
}

impl ColumnBuilder {
    fn new(col_type: ColumnType) -> Self {
        match col_type {
            ColumnType::Integer => ColumnBuilder::Integer(Int64Builder::new()),
            ColumnType::Real => ColumnBuilder::Real(Float64Builder::new()),
            ColumnType::Text => ColumnBuilder::Text(StringBuilder::new()),
            ColumnType::Blob => ColumnBuilder::Blob(BinaryBuilder::new()),
        }
    }

    fn append(&mut self, table: &str, col: &ColumnDef, v: &Value) -> Result<()> {
        // Utf8 and Binary use i32 offsets, and the Arrow builders panic past that.
        if value_bytes(v) > i32::MAX as usize {
            return Err(Error::InvalidData(format!(
                "Table '{}' column '{}' holds a value above the 2 GiB Arrow limit",
                table, col.name
            )));
        }
        match (self, v) {
            (ColumnBuilder::Integer(b), Value::Null) => b.append_null(),
            (ColumnBuilder::Integer(b), Value::Integer(i)) => b.append_value(*i),
            (ColumnBuilder::Real(b), Value::Null) => b.append_null(),
            (ColumnBuilder::Real(b), Value::Real(f)) => b.append_value(*f),
            (ColumnBuilder::Real(b), Value::Integer(i)) => b.append_value(*i as f64),
            (ColumnBuilder::Text(b), Value::Null) => b.append_null(),
            (ColumnBuilder::Text(b), Value::Text(s)) => b.append_value(s),
            (ColumnBuilder::Blob(b), Value::Null) => b.append_null(),
            (ColumnBuilder::Blob(b), Value::Blob(x)) => b.append_value(x),
            (ColumnBuilder::Blob(b), Value::Text(s)) => b.append_value(s.as_bytes()),
            (_, other) => return Err(mismatch(table, col, other)),
        }
        Ok(())
    }

    fn finish(&mut self) -> ArrayRef {
        match self {
            ColumnBuilder::Integer(b) => Arc::new(b.finish()),
            ColumnBuilder::Real(b) => Arc::new(b.finish()),
            ColumnBuilder::Text(b) => Arc::new(b.finish()),
            ColumnBuilder::Blob(b) => Arc::new(b.finish()),
        }
    }
}

fn value_bytes(v: &Value) -> usize {
    match v {
        Value::Text(s) => s.len(),
        Value::Blob(b) => b.len(),
        _ => 8,
    }
}

/// Scans `table` page by page and passes `write` record batches of at most
/// `EXPORT_BATCH_ROWS` rows and `EXPORT_BATCH_BYTES` bytes. A row above the byte limit gets
/// a batch of its own. Returns the number of rows passed on.
fn export_batches(
    db: &mut Database,
    table: &str,
    schema: &TableSchema,
    arrow_schema: &SchemaRef,
    mut write: impl FnMut(&RecordBatch) -> Result<()>,
) -> Result<u64> {
    let mut builders: Vec<ColumnBuilder> = schema
        .columns
        .iter()
        .map(|c| ColumnBuilder::new(c.col_type))
        .collect();
    let mut flush = |builders: &mut [ColumnBuilder]| {
        let arrays = builders.iter_mut().map(|b| b.finish()).collect();
        write(&RecordBatch::try_new(arrow_schema.clone(), arrays).map_err(arrow_err)?)
    };
    let (mut total, mut rows, mut bytes) = (0u64, 0usize, 0usize);
    let batch_bytes = db.memory().share(EXPORT_BATCH_BYTES);
    db.scan_batches(table, |page| {
        for row in page {
            let row_bytes: usize = row.values.iter().map(value_bytes).sum();
            if rows == EXPORT_BATCH_ROWS || (rows > 0 && bytes + row_bytes > batch_bytes) {
                flush(&mut builders)?;
                (rows, bytes) = (0, 0);
            }
            for ((b, col), v) in builders.iter_mut().zip(&schema.columns).zip(&row.values) {
                b.append(table, col, v)?;
            }
            rows += 1;
            bytes += row_bytes;
            total += 1;
        }
        Ok(())
    })?;
    if rows > 0 {
        flush(&mut builders)?;
    }
    Ok(total)
}

/// Table schema of `table` and its Arrow schema.
fn export_schema(db: &Database, table: &str) -> Result<(TableSchema, SchemaRef)> {
    let schema = db
        .table_schema(table)
        .cloned()
        .ok_or_else(|| Error::Schema(format!("No such table: '{}'", table)))?;
    let arrow_schema = arrow_schema_for(&schema);
    Ok((schema, arrow_schema))
}

/// Writes `table` as an Arrow IPC file. Returns the number of rows written.
///
/// Memory use is bounded by the decoded pages described in [`crate::export_csv`], plus one
/// record batch of at most 65,536 rows and 16 MiB. A larger row gets its own batch. A single
/// value above 2 GiB fails with `InvalidData`, because Utf8 and Binary arrays use 32-bit
/// offsets.
///
/// An error can leave partial output in `out`. The caller owns `out` and must discard it.
/// [`export_arrow_file`] does this for file paths.
pub fn export_arrow<W: Write>(db: &mut Database, table: &str, out: W) -> Result<u64> {
    let (schema, arrow_schema) = export_schema(db, table)?;
    let mut writer =
        arrow_ipc::writer::FileWriter::try_new(out, &arrow_schema).map_err(arrow_err)?;
    let rows = export_batches(db, table, &schema, &arrow_schema, |batch| {
        writer.write(batch).map_err(arrow_err)
    })?;
    writer.finish().map_err(arrow_err)?;
    Ok(rows)
}

/// Writes `table` as an Arrow IPC file at `path`, with the same rules as
/// [`export_csv_file`](crate::export_csv_file).
pub fn export_arrow_file<P: AsRef<Path>>(db: &mut Database, table: &str, path: P) -> Result<u64> {
    require_table(db, table)?;
    export_to_file(db, path.as_ref(), |db, file| export_arrow(db, table, file))
}

/// Writes `table` as a Snappy-compressed Parquet file. Returns the number of rows written.
///
/// Memory use is bounded as in [`export_arrow`], plus one row group. The writer keeps the
/// encoded row group in memory and flushes it at 1,048,576 rows or about 64 MiB.
///
/// An error can leave partial output in `out`. The caller owns `out` and must discard it.
/// [`export_parquet_file`] does this for file paths.
#[cfg(feature = "parquet")]
pub fn export_parquet<W: Write + Send>(db: &mut Database, table: &str, out: W) -> Result<u64> {
    use parquet::arrow::ArrowWriter;
    use parquet::basic::Compression;
    use parquet::file::properties::WriterProperties;
    let (schema, arrow_schema) = export_schema(db, table)?;
    let props = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_max_row_group_bytes(Some(db.memory().share(PARQUET_ROW_GROUP_BYTES).max(1)))
        .build();
    let mut writer =
        ArrowWriter::try_new(out, arrow_schema.clone(), Some(props)).map_err(parquet_err)?;
    let rows = export_batches(db, table, &schema, &arrow_schema, |batch| {
        writer.write(batch).map_err(parquet_err)
    })?;
    writer.close().map_err(parquet_err)?;
    Ok(rows)
}

/// Writes `table` as a Parquet file at `path`, with the same rules as
/// [`export_csv_file`](crate::export_csv_file).
#[cfg(feature = "parquet")]
pub fn export_parquet_file<P: AsRef<Path>>(db: &mut Database, table: &str, path: P) -> Result<u64> {
    require_table(db, table)?;
    export_to_file(db, path.as_ref(), |db, file| export_parquet(db, table, file))
}

fn require_table(db: &Database, table: &str) -> Result<()> {
    match db.table_schema(table) {
        Some(_) => Ok(()),
        None => Err(Error::Schema(format!("No such table: '{}'", table))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_schema::TimeUnit;

    #[test]
    fn time_units_validated_explicitly() {
        assert_eq!(
            column_type_for(&DataType::Time32(TimeUnit::Second), "t").unwrap(),
            ColumnType::Integer
        );
        assert_eq!(
            column_type_for(&DataType::Time32(TimeUnit::Millisecond), "t").unwrap(),
            ColumnType::Integer
        );
        assert!(column_type_for(&DataType::Time32(TimeUnit::Microsecond), "t").is_err());
        assert!(column_type_for(&DataType::Time32(TimeUnit::Nanosecond), "t").is_err());

        assert_eq!(
            column_type_for(&DataType::Time64(TimeUnit::Microsecond), "t").unwrap(),
            ColumnType::Integer
        );
        assert_eq!(
            column_type_for(&DataType::Time64(TimeUnit::Nanosecond), "t").unwrap(),
            ColumnType::Integer
        );
        assert!(column_type_for(&DataType::Time64(TimeUnit::Second), "t").is_err());
        assert!(column_type_for(&DataType::Time64(TimeUnit::Millisecond), "t").is_err());
    }
}
