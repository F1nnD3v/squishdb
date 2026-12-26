//! Stable C ABI for SquishDB.
//!
//! Exposed in the `cdylib` (`squishdb.dll` / `libsquishdb.so` / `libsquishdb.dylib`)
//! and `staticlib` (`squishdb.lib` / `libsquishdb.a`) build targets so C, C++,
//! Python, Java, C#, Go, TypeScript/JavaScript, Swift, Ruby, PHP, and other
//! languages can embed SquishDB in-process.

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::slice;
use std::sync::{Mutex, MutexGuard};

use crate::pax::CompressionProfile;
use crate::types::{Error, Value};
use crate::{Database, DbOptions, QueryResult};

const MAX_FFI_BATCH_COLS: usize = 65_536;

// ============================================================================
// Status / Error Codes
// ============================================================================

pub const SQUISHDB_OK: c_int = 0;
pub const SQUISHDB_ERR_IO: c_int = 1;
pub const SQUISHDB_ERR_CORRUPTION: c_int = 2;
pub const SQUISHDB_ERR_SQL: c_int = 3;
pub const SQUISHDB_ERR_SCHEMA: c_int = 4;
pub const SQUISHDB_ERR_INVALID: c_int = 5;
pub const SQUISHDB_ERR_BUSY: c_int = 6;
pub const SQUISHDB_ERR_PANIC: c_int = 7;
pub const SQUISHDB_ERR_NULL: c_int = 8;
pub const SQUISHDB_ERR_MEMORY: c_int = 9;

// ============================================================================
// Compression Profile Constants
// ============================================================================

pub const SQUISHDB_PROFILE_FAST: c_int = 0;
pub const SQUISHDB_PROFILE_BALANCED: c_int = 1;
pub const SQUISHDB_PROFILE_MAX: c_int = 2;
pub const SQUISHDB_PROFILE_NONE: c_int = 3;

// ============================================================================
// Result Kind & Value Type Constants
// ============================================================================

pub const SQUISHDB_RESULT_ROWS: c_int = 0;
pub const SQUISHDB_RESULT_AFFECTED: c_int = 1;
pub const SQUISHDB_RESULT_MESSAGE: c_int = 2;

pub const SQUISHDB_TYPE_NULL: c_int = 0;
pub const SQUISHDB_TYPE_INTEGER: c_int = 1;
pub const SQUISHDB_TYPE_REAL: c_int = 2;
pub const SQUISHDB_TYPE_TEXT: c_int = 3;
pub const SQUISHDB_TYPE_BLOB: c_int = 4;

static VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
static EMPTY_CSTR: &[u8] = b"\0";
static EMPTY_BYTE: u8 = 0;

thread_local! {
    static LAST_ERROR: RefCell<(c_int, Option<CString>)> = const { RefCell::new((SQUISHDB_OK, None)) };
}

fn clear_last_error() {
    let _ = LAST_ERROR.try_with(|slot| {
        let mut s = slot.borrow_mut();
        s.0 = SQUISHDB_OK;
        s.1 = None;
    });
}

fn make_cstring(msg: &str) -> CString {
    if !msg.as_bytes().contains(&0) {
        if let Ok(cs) = CString::new(msg) {
            return cs;
        }
    }
    let clean = msg.replace('\0', " ");
    CString::new(clean).unwrap_or_else(|_| CString::new("Unknown error").unwrap())
}

fn set_last_error_code(code: c_int, msg: &str) {
    let cs = make_cstring(msg);
    let _ = LAST_ERROR.try_with(|slot| {
        let mut s = slot.borrow_mut();
        s.0 = code;
        s.1 = Some(cs);
    });
}

fn error_to_code(err: &Error) -> c_int {
    let code = match err {
        Error::Io(_) => SQUISHDB_ERR_IO,
        Error::Corruption(_) => SQUISHDB_ERR_CORRUPTION,
        Error::Sql(_) => SQUISHDB_ERR_SQL,
        Error::Schema(_) => SQUISHDB_ERR_SCHEMA,
        Error::InvalidData(_) => SQUISHDB_ERR_INVALID,
        Error::Busy(_) => SQUISHDB_ERR_BUSY,
        Error::MemoryLimit(_) => SQUISHDB_ERR_MEMORY,
    };
    set_last_error_code(code, &err.to_string());
    code
}

unsafe fn cstr_to_str<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, c_int> {
    if ptr.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, &format!("Null pointer passed for {}", name));
        return Err(SQUISHDB_ERR_NULL);
    }
    CStr::from_ptr(ptr).to_str().map_err(|e| {
        set_last_error_code(SQUISHDB_ERR_INVALID, &format!("Invalid UTF-8 in {}: {}", name, e));
        SQUISHDB_ERR_INVALID
    })
}

fn string_to_c_alloc(s: String) -> *mut c_char {
    if !s.as_bytes().contains(&0) {
        if let Ok(cs) = CString::new(s) {
            return cs.into_raw();
        }
        return ptr::null_mut();
    }
    let clean = s.replace('\0', " ");
    match CString::new(clean) {
        Ok(cs) => cs.into_raw(),
        Err(_) => ptr::null_mut(),
    }
}

fn profile_from_int(v: c_int) -> Result<CompressionProfile, c_int> {
    match v {
        SQUISHDB_PROFILE_FAST => Ok(CompressionProfile::Fast),
        SQUISHDB_PROFILE_BALANCED => Ok(CompressionProfile::Balanced),
        SQUISHDB_PROFILE_MAX => Ok(CompressionProfile::Max),
        SQUISHDB_PROFILE_NONE => Ok(CompressionProfile::None),
        _ => {
            set_last_error_code(
                SQUISHDB_ERR_INVALID,
                &format!("Invalid compression profile: {}", v),
            );
            Err(SQUISHDB_ERR_INVALID)
        }
    }
}

// ============================================================================
// Opaque Handle Types
// ============================================================================

pub struct SquishDb {
    inner: Mutex<Database>,
}

impl SquishDb {
    fn new(db: Database) -> Self {
        SquishDb {
            inner: Mutex::new(db),
        }
    }

    fn lock_db(&self) -> MutexGuard<'_, Database> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct SquishParams {
    values: Vec<Value>,
}

pub struct SquishBatch {
    num_cols: usize,
    rows: Vec<Vec<Value>>,
    current: Vec<Value>,
}

enum FfiResultItem {
    Rows {
        columns: Vec<Vec<u8>>, // NUL-terminated UTF-8 names
        /// Every text ends with a NUL that is not part of the value, so C can read it in place.
        rows: Vec<Vec<Value>>,
    },
    Affected(u64),
    Message(Vec<u8>), // NUL-terminated UTF-8 message
}

pub struct SquishResults {
    items: Vec<FfiResultItem>,
    /// Statement and row where the next `squishdb_results_next_pickle` starts.
    pickle_pos: (usize, usize),
    pickle: Vec<u8>,
}

fn to_nul_terminated(s: String) -> Vec<u8> {
    let mut b = s.into_bytes();
    b.push(0);
    b
}

fn convert_results(results: Vec<QueryResult>) -> SquishResults {
    let items = results
        .into_iter()
        .map(|r| match r {
            QueryResult::Rows { columns, mut rows } => {
                for v in rows.iter_mut().flatten() {
                    if let Value::Text(s) = v {
                        s.reserve_exact(1);
                        s.push('\0');
                    }
                }
                FfiResultItem::Rows {
                    columns: columns.into_iter().map(to_nul_terminated).collect(),
                    rows,
                }
            }
            QueryResult::Affected(n) => FfiResultItem::Affected(n as u64),
            QueryResult::Message(m) => FfiResultItem::Message(to_nul_terminated(m)),
        })
        .collect();
    SquishResults {
        items,
        pickle_pos: (0, 0),
        pickle: Vec::new(),
    }
}

// ============================================================================
// Version & Error Inspection
// ============================================================================

#[no_mangle]
pub extern "C" fn squishdb_version() -> *const c_char {
    VERSION_CSTR.as_ptr() as *const c_char
}

#[no_mangle]
pub extern "C" fn squishdb_last_error() -> *const c_char {
    LAST_ERROR
        .try_with(|slot| match &slot.borrow().1 {
            Some(cs) => cs.as_ptr(),
            None => EMPTY_CSTR.as_ptr() as *const c_char,
        })
        .unwrap_or(EMPTY_CSTR.as_ptr() as *const c_char)
}

#[no_mangle]
pub extern "C" fn squishdb_last_error_code() -> c_int {
    LAST_ERROR
        .try_with(|slot| slot.borrow().0)
        .unwrap_or(SQUISHDB_OK)
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_string_free(s: *mut c_char) {
    if !s.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(CString::from_raw(s));
        }));
    }
}

// ============================================================================
// Database Lifecycle
// ============================================================================

#[no_mangle]
pub unsafe extern "C" fn squishdb_open(path: *const c_char) -> *mut SquishDb {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        let p = match cstr_to_str(path, "path") {
            Ok(s) => s,
            Err(_) => return ptr::null_mut(),
        };
        match Database::open(p) {
            Ok(db) => Box::into_raw(Box::new(SquishDb::new(db))),
            Err(e) => {
                error_to_code(&e);
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(ptr) => ptr,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in squishdb_open");
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_open_readonly(path: *const c_char) -> *mut SquishDb {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        let p = match cstr_to_str(path, "path") {
            Ok(s) => s,
            Err(_) => return ptr::null_mut(),
        };
        match Database::open_readonly(p) {
            Ok(db) => Box::into_raw(Box::new(SquishDb::new(db))),
            Err(e) => {
                error_to_code(&e);
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(ptr) => ptr,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in squishdb_open_readonly");
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_open_with_options(
    path: *const c_char,
    compression_profile: c_int,
    sync_wal: c_int,
    page_rows: usize,
    auto_checkpoint_rows: usize,
    cache_pages: usize,
    index_cache_blocks: usize,
) -> *mut SquishDb {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        let p = match cstr_to_str(path, "path") {
            Ok(s) => s,
            Err(_) => return ptr::null_mut(),
        };
        let profile = match profile_from_int(compression_profile) {
            Ok(p) => p,
            Err(_) => return ptr::null_mut(),
        };
        let mut opts = DbOptions::default();
        opts.compression = profile;
        opts.sync_wal = sync_wal != 0;
        if page_rows > 0 {
            opts.page_rows = page_rows;
        }
        if auto_checkpoint_rows > 0 {
            opts.auto_checkpoint_rows = auto_checkpoint_rows;
        }
        if cache_pages > 0 {
            opts.cache_pages = cache_pages;
        }
        if index_cache_blocks > 0 {
            opts.index_cache_blocks = index_cache_blocks;
        }
        match Database::open_with_options(p, opts) {
            Ok(db) => Box::into_raw(Box::new(SquishDb::new(db))),
            Err(e) => {
                error_to_code(&e);
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(ptr) => ptr,
        Err(_) => {
            set_last_error_code(
                SQUISHDB_ERR_PANIC,
                "Internal panic in squishdb_open_with_options",
            );
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_close(db: *mut SquishDb) {
    if !db.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(db));
        }));
    }
}

// ============================================================================
// Parameter Builder
// ============================================================================

#[no_mangle]
pub extern "C" fn squishdb_params_new() -> *mut SquishParams {
    Box::into_raw(Box::new(SquishParams { values: Vec::new() }))
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_clear(params: *mut SquishParams) {
    if !params.is_null() {
        (*params).values.clear();
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_free(params: *mut SquishParams) {
    if !params.is_null() {
        drop(Box::from_raw(params));
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_push_null(params: *mut SquishParams) {
    if !params.is_null() {
        (*params).values.push(Value::Null);
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_push_int(params: *mut SquishParams, v: i64) {
    if !params.is_null() {
        (*params).values.push(Value::Integer(v));
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_push_real(params: *mut SquishParams, v: c_double) {
    if !params.is_null() {
        (*params).values.push(Value::Real(v));
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_push_text(
    params: *mut SquishParams,
    ptr: *const c_char,
    len: usize,
) -> c_int {
    if params.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishParams pointer");
        return SQUISHDB_ERR_NULL;
    }
    if len > isize::MAX as usize {
        set_last_error_code(SQUISHDB_ERR_INVALID, "Text length exceeds maximum slice size");
        return SQUISHDB_ERR_INVALID;
    }
    let bytes = if len == 0 {
        &[]
    } else if ptr.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null text pointer with non-zero length");
        return SQUISHDB_ERR_NULL;
    } else {
        slice::from_raw_parts(ptr as *const u8, len)
    };
    match std::str::from_utf8(bytes) {
        Ok(s) => {
            (*params).values.push(Value::Text(s.to_string()));
            SQUISHDB_OK
        }
        Err(e) => {
            set_last_error_code(
                SQUISHDB_ERR_INVALID,
                &format!("Invalid UTF-8 in text parameter: {}", e),
            );
            SQUISHDB_ERR_INVALID
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_push_cstr(
    params: *mut SquishParams,
    s: *const c_char,
) -> c_int {
    if params.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishParams pointer");
        return SQUISHDB_ERR_NULL;
    }
    match cstr_to_str(s, "text") {
        Ok(text) => {
            (*params).values.push(Value::Text(text.to_string()));
            SQUISHDB_OK
        }
        Err(code) => code,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_params_push_blob(
    params: *mut SquishParams,
    data: *const u8,
    len: usize,
) -> c_int {
    if params.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishParams pointer");
        return SQUISHDB_ERR_NULL;
    }
    if len > isize::MAX as usize {
        set_last_error_code(SQUISHDB_ERR_INVALID, "Blob length exceeds maximum slice size");
        return SQUISHDB_ERR_INVALID;
    }
    let bytes = if len == 0 {
        Vec::new()
    } else if data.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null blob pointer with non-zero length");
        return SQUISHDB_ERR_NULL;
    } else {
        slice::from_raw_parts(data, len).to_vec()
    };
    (*params).values.push(Value::Blob(bytes));
    SQUISHDB_OK
}

// ============================================================================
// SQL Execution
// ============================================================================

#[no_mangle]
pub unsafe extern "C" fn squishdb_execute(
    db: *mut SquishDb,
    sql: *const c_char,
) -> *mut SquishResults {
    squishdb_execute_params(db, sql, ptr::null())
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_execute_params(
    db: *mut SquishDb,
    sql: *const c_char,
    params: *const SquishParams,
) -> *mut SquishResults {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishDb pointer");
            return ptr::null_mut();
        }
        let sql_str = match cstr_to_str(sql, "sql") {
            Ok(s) => s,
            Err(_) => return ptr::null_mut(),
        };
        let bound: &[Value] = if params.is_null() {
            &[]
        } else {
            &(*params).values
        };
        let mut guard = (*db).lock_db();
        let out = if bound.is_empty() {
            guard.execute(sql_str)
        } else {
            guard.execute_params(sql_str, bound)
        };
        match out {
            Ok(r) => Box::into_raw(Box::new(convert_results(r))),
            Err(e) => {
                error_to_code(&e);
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(ptr) => ptr,
        Err(_) => {
            set_last_error_code(
                SQUISHDB_ERR_PANIC,
                "Internal panic in squishdb_execute_params",
            );
            ptr::null_mut()
        }
    }
}

// ============================================================================
// Result Inspection
// ============================================================================

#[no_mangle]
pub unsafe extern "C" fn squishdb_results_free(res: *mut SquishResults) {
    if !res.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(res));
        }));
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_results_count(res: *const SquishResults) -> usize {
    if res.is_null() {
        return 0;
    }
    (&*res).items.len()
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_kind(
    res: *const SquishResults,
    stmt_idx: usize,
) -> c_int {
    if res.is_null() {
        return -1;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Rows { .. }) => SQUISHDB_RESULT_ROWS,
        Some(FfiResultItem::Affected(_)) => SQUISHDB_RESULT_AFFECTED,
        Some(FfiResultItem::Message(_)) => SQUISHDB_RESULT_MESSAGE,
        None => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_affected(
    res: *const SquishResults,
    stmt_idx: usize,
) -> u64 {
    if res.is_null() {
        return 0;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Affected(n)) => *n,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_message(
    res: *const SquishResults,
    stmt_idx: usize,
) -> *const c_char {
    if res.is_null() {
        return EMPTY_CSTR.as_ptr() as *const c_char;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Message(m)) => m.as_ptr() as *const c_char,
        _ => EMPTY_CSTR.as_ptr() as *const c_char,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_column_count(
    res: *const SquishResults,
    stmt_idx: usize,
) -> usize {
    if res.is_null() {
        return 0;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Rows { columns, .. }) => columns.len(),
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_column_name(
    res: *const SquishResults,
    stmt_idx: usize,
    col_idx: usize,
) -> *const c_char {
    if res.is_null() {
        return EMPTY_CSTR.as_ptr() as *const c_char;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Rows { columns, .. }) => columns
            .get(col_idx)
            .map(|c| c.as_ptr() as *const c_char)
            .unwrap_or(EMPTY_CSTR.as_ptr() as *const c_char),
        _ => EMPTY_CSTR.as_ptr() as *const c_char,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_row_count(
    res: *const SquishResults,
    stmt_idx: usize,
) -> usize {
    if res.is_null() {
        return 0;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Rows { rows, .. }) => rows.len(),
        _ => 0,
    }
}

#[inline]
unsafe fn get_value<'a>(
    res: *const SquishResults,
    stmt_idx: usize,
    row_idx: usize,
    col_idx: usize,
) -> Option<&'a Value> {
    if res.is_null() {
        return None;
    }
    match (&*res).items.get(stmt_idx) {
        Some(FfiResultItem::Rows { rows, .. }) => rows.get(row_idx).and_then(|r| r.get(col_idx)),
        _ => None,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_value_type(
    res: *const SquishResults,
    stmt_idx: usize,
    row_idx: usize,
    col_idx: usize,
) -> c_int {
    match get_value(res, stmt_idx, row_idx, col_idx) {
        Some(Value::Null) => SQUISHDB_TYPE_NULL,
        Some(Value::Integer(_)) => SQUISHDB_TYPE_INTEGER,
        Some(Value::Real(_)) => SQUISHDB_TYPE_REAL,
        Some(Value::Text(_)) => SQUISHDB_TYPE_TEXT,
        Some(Value::Blob(_)) => SQUISHDB_TYPE_BLOB,
        None => -1,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_value_int(
    res: *const SquishResults,
    stmt_idx: usize,
    row_idx: usize,
    col_idx: usize,
) -> i64 {
    match get_value(res, stmt_idx, row_idx, col_idx) {
        Some(Value::Integer(i)) => *i,
        _ => 0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_value_real(
    res: *const SquishResults,
    stmt_idx: usize,
    row_idx: usize,
    col_idx: usize,
) -> c_double {
    match get_value(res, stmt_idx, row_idx, col_idx) {
        Some(Value::Real(f)) => *f,
        Some(Value::Integer(i)) => *i as f64,
        _ => 0.0,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_value_text(
    res: *const SquishResults,
    stmt_idx: usize,
    row_idx: usize,
    col_idx: usize,
    out_len: *mut usize,
) -> *const c_char {
    match get_value(res, stmt_idx, row_idx, col_idx) {
        Some(Value::Text(s)) => {
            if !out_len.is_null() {
                *out_len = s.len() - 1;
            }
            s.as_ptr() as *const c_char
        }
        _ => {
            if !out_len.is_null() {
                *out_len = 0;
            }
            EMPTY_CSTR.as_ptr() as *const c_char
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_result_value_blob(
    res: *const SquishResults,
    stmt_idx: usize,
    row_idx: usize,
    col_idx: usize,
    out_len: *mut usize,
) -> *const u8 {
    match get_value(res, stmt_idx, row_idx, col_idx) {
        Some(Value::Blob(b)) => {
            if !out_len.is_null() {
                *out_len = b.len();
            }
            if b.is_empty() {
                &EMPTY_BYTE as *const u8
            } else {
                b.as_ptr()
            }
        }
        _ => {
            if !out_len.is_null() {
                *out_len = 0;
            }
            &EMPTY_BYTE as *const u8
        }
    }
}

// ============================================================================
// Results as Python Pickles
// ============================================================================

/// A part ends after the row that reaches this size, so a large result needs no second full copy.
const PICKLE_PART_BYTES: usize = 1 << 20;

// Opcodes of pickle protocol 4. They only build plain data, never import or call anything.
const PICKLE_PROTO_4: &[u8] = b"\x80\x04";
const PICKLE_TRUE: u8 = 0x88;
const PICKLE_FALSE: u8 = 0x89;
const PICKLE_LONG1: u8 = 0x8a;

/// Writes the opcode for the length of `bytes` (1, 4 or 8 length bytes), the length and `bytes`.
fn pickle_bytes(out: &mut Vec<u8>, opcodes: [u8; 3], bytes: &[u8]) {
    let len = bytes.len();
    if let Ok(n) = u8::try_from(len) {
        out.extend_from_slice(&[opcodes[0], n]);
    } else if let Ok(n) = u32::try_from(len) {
        out.push(opcodes[1]);
        out.extend_from_slice(&n.to_le_bytes());
    } else {
        out.push(opcodes[2]);
        out.extend_from_slice(&(len as u64).to_le_bytes());
    }
    out.extend_from_slice(bytes);
}

/// `text` is UTF-8 with a trailing NUL that is not part of the value.
fn pickle_text(out: &mut Vec<u8>, text: &[u8]) {
    pickle_bytes(out, [0x8c, b'X', 0x8d], &text[..text.len() - 1]);
}

fn pickle_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.push(b'N'),
        Value::Integer(i) => {
            if let Ok(small) = i32::try_from(*i) {
                out.push(b'J');
                out.extend_from_slice(&small.to_le_bytes());
            } else {
                out.extend_from_slice(&[PICKLE_LONG1, 8]);
                out.extend_from_slice(&i.to_le_bytes());
            }
        }
        Value::Real(f) => {
            out.push(b'G');
            out.extend_from_slice(&f.to_be_bytes());
        }
        Value::Text(s) => pickle_text(out, s.as_bytes()),
        Value::Blob(b) => pickle_bytes(out, [b'C', b'B', 0x8e], b),
    }
}

/// Appends a list of row tuples, from `*row` until the part is full. Moves `*row` past them.
/// Takes at least one row, even into a part that long column names already filled.
fn pickle_rows(out: &mut Vec<u8>, rows: &[Vec<Value>], row: &mut usize) {
    out.extend_from_slice(b"](");
    for values in &rows[*row..] {
        out.push(b'(');
        for value in values {
            pickle_value(out, value);
        }
        out.push(b't');
        *row += 1;
        if out.len() >= PICKLE_PART_BYTES {
            break;
        }
    }
    out.push(b'e');
}

impl SquishResults {
    /// Writes the next part to `self.pickle` as `(rows, results, more)`.
    fn pickle_next(&mut self) {
        let out = &mut self.pickle;
        out.clear();
        out.extend_from_slice(PICKLE_PROTO_4);
        out.push(b'(');
        let (stmt, row) = &mut self.pickle_pos;

        // Rows of the result that the last part left unfinished.
        match self.items.get(*stmt) {
            Some(FfiResultItem::Rows { rows, .. }) if *row > 0 => {
                pickle_rows(out, rows, row);
                if *row == rows.len() {
                    (*stmt, *row) = (*stmt + 1, 0);
                }
            }
            _ => out.extend_from_slice(b"]"),
        }

        out.extend_from_slice(b"](");
        while *row == 0 && out.len() < PICKLE_PART_BYTES {
            let Some(item) = self.items.get(*stmt) else { break };
            out.extend_from_slice(b"}(");
            pickle_text(out, b"kind\0");
            match item {
                FfiResultItem::Rows { columns, rows } => {
                    pickle_text(out, b"rows\0");
                    pickle_text(out, b"columns\0");
                    out.extend_from_slice(b"](");
                    for name in columns {
                        pickle_text(out, name);
                    }
                    out.push(b'e');
                    pickle_text(out, b"rows\0");
                    pickle_rows(out, rows, row);
                    if *row == rows.len() {
                        *row = 0;
                    }
                }
                FfiResultItem::Affected(n) => {
                    pickle_text(out, b"affected\0");
                    pickle_text(out, b"affected\0");
                    // The ninth byte keeps a count above i64::MAX positive.
                    out.extend_from_slice(&[PICKLE_LONG1, 9]);
                    out.extend_from_slice(&n.to_le_bytes());
                    out.push(0);
                }
                FfiResultItem::Message(m) => {
                    pickle_text(out, b"message\0");
                    pickle_text(out, b"message\0");
                    pickle_text(out, m);
                }
            }
            out.push(b'u');
            if *row == 0 {
                *stmt += 1;
            }
        }
        out.push(b'e');
        let more = *stmt < self.items.len();
        out.push(if more { PICKLE_TRUE } else { PICKLE_FALSE });
        out.extend_from_slice(b"t.");
    }
}

/// Returns the next part of the results as a pickle, for bindings to Python.
///
/// A part is the tuple `(rows, results, more)`. `rows` continues the last result of the part
/// before, `results` is a list of new results, and `more` tells whether to call again. The bytes
/// belong to `res` and stay valid until the next call or `squishdb_results_free`.
#[no_mangle]
pub unsafe extern "C" fn squishdb_results_next_pickle(
    res: *mut SquishResults,
    out_len: *mut usize,
) -> *const u8 {
    if res.is_null() || out_len.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishResults or length pointer");
        return ptr::null();
    }
    match catch_unwind(AssertUnwindSafe(|| (*res).pickle_next())) {
        Ok(()) => {
            *out_len = (*res).pickle.len();
            (*res).pickle.as_ptr()
        }
        Err(_) => {
            set_last_error_code(
                SQUISHDB_ERR_PANIC,
                "Internal panic in squishdb_results_next_pickle",
            );
            ptr::null()
        }
    }
}

// ============================================================================
// High-Throughput Batch Insert Builder
// ============================================================================

#[no_mangle]
pub extern "C" fn squishdb_batch_new(num_cols: usize) -> *mut SquishBatch {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if num_cols == 0 || num_cols > MAX_FFI_BATCH_COLS {
            set_last_error_code(
                SQUISHDB_ERR_INVALID,
                &format!(
                    "Invalid batch column count {} (expected 1..={})",
                    num_cols, MAX_FFI_BATCH_COLS
                ),
            );
            return ptr::null_mut();
        }
        Box::into_raw(Box::new(SquishBatch {
            num_cols,
            rows: Vec::new(),
            current: Vec::with_capacity(num_cols),
        }))
    }));
    match res {
        Ok(p) => p,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in squishdb_batch_new");
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_free(batch: *mut SquishBatch) {
    if !batch.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            drop(Box::from_raw(batch));
        }));
    }
}

#[inline]
unsafe fn batch_push_val(batch: *mut SquishBatch, val: Value) {
    let b = &mut *batch;
    b.current.push(val);
    if b.current.len() >= b.num_cols {
        let cap = b.num_cols;
        let row = std::mem::replace(&mut b.current, Vec::with_capacity(cap));
        b.rows.push(row);
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_push_null(batch: *mut SquishBatch) {
    if !batch.is_null() {
        batch_push_val(batch, Value::Null);
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_push_int(batch: *mut SquishBatch, v: i64) {
    if !batch.is_null() {
        batch_push_val(batch, Value::Integer(v));
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_push_real(batch: *mut SquishBatch, v: c_double) {
    if !batch.is_null() {
        batch_push_val(batch, Value::Real(v));
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_push_text(
    batch: *mut SquishBatch,
    ptr: *const c_char,
    len: usize,
) -> c_int {
    if batch.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishBatch pointer");
        return SQUISHDB_ERR_NULL;
    }
    if len > isize::MAX as usize {
        set_last_error_code(SQUISHDB_ERR_INVALID, "Text length exceeds maximum slice size");
        return SQUISHDB_ERR_INVALID;
    }
    let bytes = if len == 0 {
        &[]
    } else if ptr.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null text pointer with non-zero length");
        return SQUISHDB_ERR_NULL;
    } else {
        slice::from_raw_parts(ptr as *const u8, len)
    };
    match std::str::from_utf8(bytes) {
        Ok(s) => {
            batch_push_val(batch, Value::Text(s.to_string()));
            SQUISHDB_OK
        }
        Err(e) => {
            set_last_error_code(
                SQUISHDB_ERR_INVALID,
                &format!("Invalid UTF-8 in batch text: {}", e),
            );
            SQUISHDB_ERR_INVALID
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_push_cstr(
    batch: *mut SquishBatch,
    s: *const c_char,
) -> c_int {
    if batch.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishBatch pointer");
        return SQUISHDB_ERR_NULL;
    }
    match cstr_to_str(s, "text") {
        Ok(text) => {
            batch_push_val(batch, Value::Text(text.to_string()));
            SQUISHDB_OK
        }
        Err(code) => code,
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_batch_push_blob(
    batch: *mut SquishBatch,
    data: *const u8,
    len: usize,
) -> c_int {
    if batch.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishBatch pointer");
        return SQUISHDB_ERR_NULL;
    }
    if len > isize::MAX as usize {
        set_last_error_code(SQUISHDB_ERR_INVALID, "Blob length exceeds maximum slice size");
        return SQUISHDB_ERR_INVALID;
    }
    let bytes = if len == 0 {
        Vec::new()
    } else if data.is_null() {
        set_last_error_code(SQUISHDB_ERR_NULL, "Null blob pointer with non-zero length");
        return SQUISHDB_ERR_NULL;
    } else {
        slice::from_raw_parts(data, len).to_vec()
    };
    batch_push_val(batch, Value::Blob(bytes));
    SQUISHDB_OK
}

unsafe fn run_batch_insert(
    db: *mut SquishDb,
    table: *const c_char,
    batch: *mut SquishBatch,
    bulk: bool,
) -> i64 {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() || batch.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null pointer passed to batch insert");
            return -1;
        }
        let tbl = match cstr_to_str(table, "table") {
            Ok(s) => s,
            Err(_) => return -1,
        };
        let b = &mut *batch;
        if !b.current.is_empty() {
            set_last_error_code(
                SQUISHDB_ERR_INVALID,
                "Incomplete row in SquishBatch (column count mismatch)",
            );
            return -1;
        }
        let rows = std::mem::take(&mut b.rows);
        let mut guard = (*db).lock_db();
        let r = if bulk {
            guard.bulk_insert(tbl, rows)
        } else {
            guard.insert_batch(tbl, rows)
        };
        match r {
            Ok(n) => n as i64,
            Err(e) => {
                error_to_code(&e);
                -1
            }
        }
    }));
    match res {
        Ok(n) => n,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in batch insert");
            -1
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_insert_batch(
    db: *mut SquishDb,
    table: *const c_char,
    batch: *mut SquishBatch,
) -> i64 {
    run_batch_insert(db, table, batch, false)
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_bulk_insert(
    db: *mut SquishDb,
    table: *const c_char,
    batch: *mut SquishBatch,
) -> i64 {
    run_batch_insert(db, table, batch, true)
}

// ============================================================================
// Transactions, Maintenance & Introspection
// ============================================================================

unsafe fn run_db_op<F>(db: *mut SquishDb, op_name: &str, f: F) -> c_int
where
    F: FnOnce(&mut Database) -> crate::types::Result<()>,
{
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishDb pointer");
            return SQUISHDB_ERR_NULL;
        }
        let mut guard = (*db).lock_db();
        match f(&mut guard) {
            Ok(()) => SQUISHDB_OK,
            Err(e) => error_to_code(&e),
        }
    }));
    match res {
        Ok(code) => code,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, &format!("Internal panic in {}", op_name));
            SQUISHDB_ERR_PANIC
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_begin(db: *mut SquishDb) -> c_int {
    run_db_op(db, "squishdb_begin", |d| d.begin())
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_commit(db: *mut SquishDb) -> c_int {
    run_db_op(db, "squishdb_commit", |d| d.commit())
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_rollback(db: *mut SquishDb) -> c_int {
    run_db_op(db, "squishdb_rollback", |d| d.rollback())
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_in_transaction(db: *const SquishDb) -> c_int {
    if db.is_null() {
        return 0;
    }
    let res = catch_unwind(AssertUnwindSafe(|| {
        let guard = (*db).lock_db();
        if guard.in_transaction() {
            1
        } else {
            0
        }
    }));
    res.unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_checkpoint(db: *mut SquishDb) -> c_int {
    run_db_op(db, "squishdb_checkpoint", |d| d.checkpoint())
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_vacuum(db: *mut SquishDb) -> c_int {
    run_db_op(db, "squishdb_vacuum", |d| d.vacuum())
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_backup_to(
    db: *mut SquishDb,
    dest_path: *const c_char,
) -> c_int {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishDb pointer");
            return SQUISHDB_ERR_NULL;
        }
        let dest = match cstr_to_str(dest_path, "dest_path") {
            Ok(s) => s,
            Err(code) => return code,
        };
        let mut guard = (*db).lock_db();
        match guard.backup_to(dest) {
            Ok(()) => SQUISHDB_OK,
            Err(e) => error_to_code(&e),
        }
    }));
    match res {
        Ok(code) => code,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in squishdb_backup_to");
            SQUISHDB_ERR_PANIC
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_stats_report(db: *const SquishDb) -> *mut c_char {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishDb pointer");
            return ptr::null_mut();
        }
        let guard = (*db).lock_db();
        match guard.stats() {
            Ok(s) => string_to_c_alloc(s.format_report()),
            Err(e) => {
                error_to_code(&e);
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(p) => p,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in squishdb_stats_report");
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_stats_json(db: *const SquishDb) -> *mut c_char {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishDb pointer");
            return ptr::null_mut();
        }
        let guard = (*db).lock_db();
        match guard.stats() {
            Ok(s) => string_to_c_alloc(s.to_json()),
            Err(e) => {
                error_to_code(&e);
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(p) => p,
        Err(_) => {
            set_last_error_code(SQUISHDB_ERR_PANIC, "Internal panic in squishdb_stats_json");
            ptr::null_mut()
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn squishdb_table_names_json(db: *const SquishDb) -> *mut c_char {
    clear_last_error();
    let res = catch_unwind(AssertUnwindSafe(|| {
        if db.is_null() {
            set_last_error_code(SQUISHDB_ERR_NULL, "Null SquishDb pointer");
            return ptr::null_mut();
        }
        let names = (*db).lock_db().table_names();
        let mut out = String::from("[");
        for (i, n) in names.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push('"');
            for ch in n.chars() {
                match ch {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
        }
        out.push(']');
        string_to_c_alloc(out)
    }));
    match res {
        Ok(p) => p,
        Err(_) => {
            set_last_error_code(
                SQUISHDB_ERR_PANIC,
                "Internal panic in squishdb_table_names_json",
            );
            ptr::null_mut()
        }
    }
}

// ============================================================================
// WebAssembly Memory Helpers
// ============================================================================

/// Allocates `len` bytes in wasm linear memory aligned to `u64` so a JavaScript
/// host can pass strings and pointer out-parameters (`out_len: *mut usize`) to
/// the functions above. Returns null when `len` is 0 or the layout is invalid.
/// Free with `squishdb_wasm_free`.
#[cfg(target_family = "wasm")]
#[no_mangle]
pub extern "C" fn squishdb_wasm_alloc(len: usize) -> *mut u8 {
    if len == 0 {
        return ptr::null_mut();
    }
    match std::alloc::Layout::from_size_align(len, std::mem::align_of::<u64>()) {
        Ok(layout) => unsafe { std::alloc::alloc(layout) },
        Err(_) => ptr::null_mut(),
    }
}

/// Frees a buffer from `squishdb_wasm_alloc`. `len` must match the allocation.
#[cfg(target_family = "wasm")]
#[no_mangle]
pub unsafe extern "C" fn squishdb_wasm_free(p: *mut u8, len: usize) {
    if p.is_null() || len == 0 {
        return;
    }
    if let Ok(layout) = std::alloc::Layout::from_size_align(len, std::mem::align_of::<u64>()) {
        std::alloc::dealloc(p, layout);
    }
}
