//! Persistent newline-delimited JSON-RPC over stdin/stdout (`squishdb rpc`).
//!
//! Zero external crate dependencies. Allows any runtime (Node.js without native
//! addons, PHP, Ruby, Swift, Dart, shell pipelines, etc.) to keep an open
//! `Database` session with parameterized queries, transactions, blobs, and bulk
//! inserts at sub-millisecond per-query overhead.

use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::io::{self, BufRead, BufWriter, Write};

use crate::types::{Error, Result, Value};
use crate::{Database, QueryResult};

const JS_MAX_SAFE_INT: i64 = 9_007_199_254_740_991;
const MAX_JSON_DEPTH: usize = 128;
const MAX_RPC_LINE_BYTES: usize = 64 * 1024 * 1024; // 64 MiB per request line

// ============================================================================
// Minimal zero-dependency JSON parser & encoder + Base64
// ============================================================================

#[derive(Debug, Clone)]
pub(crate) enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(HashMap<String, Json>),
}

impl Json {
    /// Parses a document that holds exactly one value.
    pub(crate) fn parse(text: &str) -> Result<Json> {
        let mut parser = JsonParser::new(text);
        let value = parser.parse_value()?;
        parser.skip_ws();
        if parser.pos < text.len() {
            return Err(Error::InvalidData("Trailing data after the JSON value".into()));
        }
        Ok(value)
    }
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self {
        JsonParser {
            src: s,
            bytes: s.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<Json> {
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| Error::InvalidData("Unexpected EOF in JSON".into()))?;
        match b {
            b'n' => {
                self.expect_bytes(b"null")?;
                Ok(Json::Null)
            }
            b't' => {
                self.expect_bytes(b"true")?;
                Ok(Json::Bool(true))
            }
            b'f' => {
                self.expect_bytes(b"false")?;
                Ok(Json::Bool(false))
            }
            b'"' => Ok(Json::Str(self.parse_string()?)),
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(Error::InvalidData(format!(
                "Unexpected JSON byte '{}' at {}",
                b as char, self.pos
            ))),
        }
    }

    fn expect_bytes(&mut self, lit: &[u8]) -> Result<()> {
        if self.bytes.len().saturating_sub(self.pos) < lit.len()
            || &self.bytes[self.pos..self.pos + lit.len()] != lit
        {
            return Err(Error::InvalidData("Invalid JSON literal".into()));
        }
        self.pos += lit.len();
        Ok(())
    }

    fn parse_string(&mut self) -> Result<String> {
        if self.peek() != Some(b'"') {
            return Err(Error::InvalidData("Expected '\"'".into()));
        }
        self.pos += 1;
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                out.push_str(&self.src[chunk_start..self.pos]);
                self.pos += 1;
                if self.pos >= self.bytes.len() {
                    return Err(Error::InvalidData("Unterminated escape in JSON string".into()));
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // UTF-16 surrogate pair
                            if self.pos + 2 <= self.bytes.len()
                                && self.bytes[self.pos] == b'\\'
                                && self.bytes[self.pos + 1] == b'u'
                            {
                                self.pos += 2;
                                let low = self.parse_hex4()?;
                                if (0xDC00..=0xDFFF).contains(&low) {
                                    let cp = 0x10000
                                        + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push(ch);
                                        chunk_start = self.pos;
                                        continue;
                                    }
                                }
                            }
                            return Err(Error::InvalidData("Invalid Unicode surrogate pair".into()));
                        }
                        let ch = char::from_u32(code as u32)
                            .ok_or_else(|| Error::InvalidData("Invalid Unicode scalar".into()))?;
                        out.push(ch);
                    }
                    _ => return Err(Error::InvalidData("Invalid JSON escape".into())),
                }
                chunk_start = self.pos;
            } else if b < 0x20 {
                return Err(Error::InvalidData(
                    "Unescaped control character in JSON string".into(),
                ));
            } else {
                // `self.src` is already valid UTF-8, and `"`/`\`/control bytes are all ASCII (< 0x80),
                // so any byte stops only at UTF-8 char boundaries.
                self.pos += 1;
            }
        }
        Err(Error::InvalidData("Unterminated JSON string".into()))
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        if self.bytes.len().saturating_sub(self.pos) < 4 {
            return Err(Error::InvalidData("Incomplete \\uXXXX escape".into()));
        }
        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| Error::InvalidData("Invalid hex escape".into()))?;
        self.pos += 4;
        u16::from_str_radix(hex, 16)
            .map_err(|_| Error::InvalidData("Invalid hex digits in \\uXXXX".into()))
    }

    fn parse_number(&mut self) -> Result<Json> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(Error::InvalidData(
                        "Leading zeros are not allowed in JSON numbers".into(),
                    ));
                }
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(Error::InvalidData("Invalid JSON number".into())),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            let frac_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err(Error::InvalidData("Expected digit after decimal point".into()));
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err(Error::InvalidData("Expected digit in exponent".into()));
            }
        }
        let raw = &self.src[start..self.pos];
        if is_float {
            let f: f64 = raw
                .parse()
                .map_err(|_| Error::InvalidData(format!("Invalid JSON float: {}", raw)))?;
            if !f.is_finite() {
                return Err(Error::InvalidData(format!(
                    "Non-finite JSON number overflow: {}",
                    raw
                )));
            }
            Ok(Json::Float(f))
        } else {
            let i = raw.parse::<i64>().map_err(|_| {
                Error::InvalidData(format!(
                    "JSON integer out of 64-bit signed range: {}",
                    raw
                ))
            })?;
            Ok(Json::Int(i))
        }
    }

    fn parse_array(&mut self) -> Result<Json> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(Error::InvalidData("JSON nesting depth limit exceeded".into()));
        }
        self.pos += 1; // '['
        let mut arr = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Arr(arr));
        }
        loop {
            arr.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Json::Arr(arr));
                }
                _ => return Err(Error::InvalidData("Expected ',' or ']' in JSON array".into())),
            }
        }
    }

    fn parse_object(&mut self) -> Result<Json> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(Error::InvalidData("JSON nesting depth limit exceeded".into()));
        }
        self.pos += 1; // '{'
        let mut map = HashMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(Json::Obj(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(Error::InvalidData("Expected ':' in JSON object".into()));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(Json::Obj(map));
                }
                _ => return Err(Error::InvalidData("Expected ',' or '}' in JSON object".into())),
            }
        }
    }
}

pub(crate) fn json_escape(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode_into(input: &[u8], out: &mut String) {
    out.reserve(((input.len() + 2) / 3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((n >> 18) & 63) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64_TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64_TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
}

fn b64_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(s: &str) -> Result<Vec<u8>> {
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return Err(Error::InvalidData("Invalid base64 length".into()));
    }
    let total_chunks = bytes.len() / 4;
    let mut out = Vec::with_capacity(total_chunks * 3);
    for (idx, chunk) in bytes.chunks(4).enumerate() {
        let is_last = idx + 1 == total_chunks;
        let v0 = b64_val(chunk[0]).ok_or_else(|| Error::InvalidData("Invalid base64".into()))?;
        let v1 = b64_val(chunk[1]).ok_or_else(|| Error::InvalidData("Invalid base64".into()))?;
        out.push(((v0 << 2) | (v1 >> 4)) as u8);
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(Error::InvalidData("Invalid base64 padding".into()));
            }
        } else {
            let v2 =
                b64_val(chunk[2]).ok_or_else(|| Error::InvalidData("Invalid base64".into()))?;
            out.push((((v1 & 0xF) << 4) | (v2 >> 2)) as u8);
            if chunk[3] == b'=' {
                if !is_last {
                    return Err(Error::InvalidData("Invalid base64 padding".into()));
                }
            } else {
                let v3 = b64_val(chunk[3])
                    .ok_or_else(|| Error::InvalidData("Invalid base64".into()))?;
                out.push((((v2 & 0x3) << 6) | v3) as u8);
            }
        }
    }
    Ok(out)
}

fn json_to_value(j: &Json) -> Result<Value> {
    match j {
        Json::Null => Ok(Value::Null),
        Json::Bool(b) => Ok(Value::Integer(if *b { 1 } else { 0 })),
        Json::Int(i) => Ok(Value::Integer(*i)),
        Json::Float(f) => Ok(Value::Real(*f)),
        Json::Str(s) => Ok(Value::Text(s.clone())),
        Json::Obj(map) => {
            if let Some(Json::Str(b64)) = map.get("$blob") {
                return Ok(Value::Blob(base64_decode(b64)?));
            }
            if let Some(Json::Str(int_s)) = map.get("$int") {
                let i = int_s
                    .parse::<i64>()
                    .map_err(|_| Error::InvalidData(format!("Invalid $int: {}", int_s)))?;
                return Ok(Value::Integer(i));
            }
            if let Some(v) = map.get("$real") {
                match v {
                    Json::Str(s) => match s.as_str() {
                        "NaN" => return Ok(Value::Real(f64::NAN)),
                        "Infinity" => return Ok(Value::Real(f64::INFINITY)),
                        "-Infinity" => return Ok(Value::Real(f64::NEG_INFINITY)),
                        other => {
                            let f: f64 = other.parse().map_err(|_| {
                                Error::InvalidData(format!("Invalid $real: {}", other))
                            })?;
                            return Ok(Value::Real(f));
                        }
                    },
                    Json::Float(f) => return Ok(Value::Real(*f)),
                    Json::Int(i) => return Ok(Value::Real(*i as f64)),
                    _ => {}
                }
            }
            Err(Error::InvalidData(
                "Unsupported JSON object as SQL value (expected $blob, $int, or $real)".into(),
            ))
        }
        Json::Arr(_) => Err(Error::InvalidData(
            "JSON array cannot be bound directly as a single SQL value".into(),
        )),
    }
}

fn write_value_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Integer(i) => {
            if i.unsigned_abs() <= (JS_MAX_SAFE_INT as u64) {
                let _ = write!(out, "{}", i);
            } else {
                let _ = write!(out, "{{\"$int\":\"{}\"}}", i);
            }
        }
        Value::Real(f) => {
            if f.is_nan() {
                out.push_str("{\"$real\":\"NaN\"}");
            } else if f.is_infinite() {
                if f.is_sign_positive() {
                    out.push_str("{\"$real\":\"Infinity\"}");
                } else {
                    out.push_str("{\"$real\":\"-Infinity\"}");
                }
            } else {
                // Format cleanly so floats always preserve decimal/IEEE-754 representation
                let _ = write!(out, "{:?}", f);
            }
        }
        Value::Text(s) => json_escape(s, out),
        Value::Blob(b) => {
            out.push_str("{\"$blob\":\"");
            base64_encode_into(b, out);
            out.push_str("\"}");
        }
    }
}

fn write_results_json(results: &[QueryResult], out: &mut String) {
    out.push('[');
    for (i, res) in results.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match res {
            QueryResult::Rows { columns, rows } => {
                out.push_str("{\"kind\":\"rows\",\"columns\":[");
                for (ci, c) in columns.iter().enumerate() {
                    if ci > 0 {
                        out.push(',');
                    }
                    json_escape(c, out);
                }
                out.push_str("],\"rows\":[");
                for (ri, r) in rows.iter().enumerate() {
                    if ri > 0 {
                        out.push(',');
                    }
                    out.push('[');
                    for (vi, v) in r.iter().enumerate() {
                        if vi > 0 {
                            out.push(',');
                        }
                        write_value_json(v, out);
                    }
                    out.push(']');
                }
                out.push_str("]}");
            }
            QueryResult::Affected(n) => {
                let _ = write!(out, "{{\"kind\":\"affected\",\"affected\":{}}}", n);
            }
            QueryResult::Message(m) => {
                out.push_str("{\"kind\":\"message\",\"message\":");
                json_escape(m, out);
                out.push('}');
            }
        }
    }
    out.push(']');
}

fn error_code_str(err: &Error) -> &'static str {
    match err {
        Error::Io(_) => "Io",
        Error::Corruption(_) => "Corruption",
        Error::Sql(_) => "Sql",
        Error::Schema(_) => "Schema",
        Error::InvalidData(_) => "InvalidData",
        Error::Busy(_) => "Busy",
        Error::MemoryLimit(_) => "MemoryLimit",
    }
}

fn format_id(id: Option<&Json>) -> String {
    match id {
        Some(Json::Int(i)) => i.to_string(),
        Some(Json::Str(s)) => {
            let mut o = String::new();
            json_escape(s, &mut o);
            o
        }
        _ => "null".to_string(),
    }
}

fn handle_request(db: &mut Database, map: &HashMap<String, Json>) -> (bool, Result<String>) {
    let method = match map.get("method") {
        Some(Json::Str(s)) => s.as_str(),
        _ => return (false, Err(Error::InvalidData("Missing 'method' field".into()))),
    };

    match method {
        "ping" => {
            let stats_ro = db.stats().map(|s| s.read_only).unwrap_or(false);
            (
                false,
                Ok(format!(
                    "{{\"version\":\"{}\",\"read_only\":{}}}",
                    env!("CARGO_PKG_VERSION"),
                    stats_ro
                )),
            )
        }
        "execute" => {
            let sql = match map.get("sql") {
                Some(Json::Str(s)) => s.as_str(),
                _ => return (false, Err(Error::InvalidData("Missing 'sql' string".into()))),
            };
            let params: Vec<Value> = match map.get("params") {
                None | Some(Json::Null) => Vec::new(),
                Some(Json::Arr(arr)) => {
                    let mut v = Vec::with_capacity(arr.len());
                    for item in arr {
                        match json_to_value(item) {
                            Ok(val) => v.push(val),
                            Err(e) => return (false, Err(e)),
                        }
                    }
                    v
                }
                _ => {
                    return (
                        false,
                        Err(Error::InvalidData("'params' must be an array".into())),
                    )
                }
            };
            let res = if params.is_empty() {
                db.execute(sql)
            } else {
                db.execute_params(sql, &params)
            };
            (
                false,
                res.map(|r| {
                    let mut out = String::new();
                    write_results_json(&r, &mut out);
                    out
                }),
            )
        }
        "begin" => (false, db.begin().map(|_| "true".to_string())),
        "commit" => (false, db.commit().map(|_| "true".to_string())),
        "rollback" => (false, db.rollback().map(|_| "true".to_string())),
        "in_transaction" => (
            false,
            Ok(if db.in_transaction() { "true" } else { "false" }.to_string()),
        ),
        "checkpoint" => (false, db.checkpoint().map(|_| "true".to_string())),
        "vacuum" => (false, db.vacuum().map(|_| "true".to_string())),
        "backup_to" => {
            let path = match map.get("path") {
                Some(Json::Str(s)) => s.as_str(),
                _ => return (false, Err(Error::InvalidData("Missing 'path' string".into()))),
            };
            (false, db.backup_to(path).map(|_| "true".to_string()))
        }
        "stats" => (false, db.stats().map(|s| s.to_json())),
        "tables" => {
            let names = db.table_names();
            let mut out = String::from("[");
            for (i, n) in names.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                json_escape(n, &mut out);
            }
            out.push(']');
            (false, Ok(out))
        }
        "insert_batch" | "bulk_insert" => {
            let table = match map.get("table") {
                Some(Json::Str(s)) => s.as_str(),
                _ => return (false, Err(Error::InvalidData("Missing 'table' string".into()))),
            };
            let rows_json = match map.get("rows") {
                Some(Json::Arr(a)) => a,
                _ => return (false, Err(Error::InvalidData("Missing 'rows' array".into()))),
            };
            let mut rows = Vec::with_capacity(rows_json.len());
            for r in rows_json {
                match r {
                    Json::Arr(cols) => {
                        let mut row = Vec::with_capacity(cols.len());
                        for c in cols {
                            match json_to_value(c) {
                                Ok(v) => row.push(v),
                                Err(e) => return (false, Err(e)),
                            }
                        }
                        rows.push(row);
                    }
                    _ => {
                        return (
                            false,
                            Err(Error::InvalidData("Each item in 'rows' must be an array".into())),
                        )
                    }
                }
            }
            let r = if method == "bulk_insert" {
                db.bulk_insert(table, rows)
            } else {
                db.insert_batch(table, rows)
            };
            (false, r.map(|n| n.to_string()))
        }
        "close" => (true, Ok("true".to_string())),
        other => (
            false,
            Err(Error::InvalidData(format!("Unknown RPC method: '{}'", other))),
        ),
    }
}

enum LineRead {
    Eof,
    Ok,
    TooLarge,
}

fn read_capped_line<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<LineRead> {
    buf.clear();
    let mut exceeded = false;
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            if exceeded {
                return Ok(LineRead::TooLarge);
            }
            return Ok(if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Ok
            });
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            if !exceeded {
                if buf.len() + nl <= max_bytes {
                    buf.extend_from_slice(&avail[..nl]);
                } else {
                    exceeded = true;
                }
            }
            reader.consume(nl + 1);
            return Ok(if exceeded {
                LineRead::TooLarge
            } else {
                LineRead::Ok
            });
        } else {
            let len = avail.len();
            if !exceeded {
                if buf.len() + len <= max_bytes {
                    buf.extend_from_slice(avail);
                } else {
                    exceeded = true;
                    buf.clear();
                }
            }
            reader.consume(len);
        }
    }
}

pub fn run_rpc_loop(mut db: Database) -> Result<()> {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut writer = BufWriter::new(stdout.lock());
    let mut line_buf: Vec<u8> = Vec::with_capacity(4096);
    let mut resp_buf: String = String::with_capacity(4096);

    loop {
        match read_capped_line(&mut reader, &mut line_buf, MAX_RPC_LINE_BYTES)? {
            LineRead::Eof => break,
            LineRead::TooLarge => {
                writeln!(
                    writer,
                    "{{\"id\":null,\"ok\":false,\"error\":{{\"code\":\"InvalidData\",\"message\":\"RPC request exceeds 64 MiB line limit\"}}}}"
                )?;
                writer.flush()?;
                continue;
            }
            LineRead::Ok => {}
        }
        let line = match std::str::from_utf8(&line_buf) {
            Ok(s) => s,
            Err(_) => {
                writeln!(
                    writer,
                    "{{\"id\":null,\"ok\":false,\"error\":{{\"code\":\"InvalidData\",\"message\":\"RPC request is not valid UTF-8\"}}}}"
                )?;
                writer.flush()?;
                continue;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parser = JsonParser::new(trimmed);
        let req = match parser.parse_value().and_then(|val| {
            parser.skip_ws();
            if parser.pos != parser.bytes.len() {
                Err(Error::InvalidData("Trailing characters after JSON object".into()))
            } else {
                Ok(val)
            }
        }) {
            Ok(Json::Obj(m)) => m,
            Ok(_) => {
                writeln!(
                    writer,
                    "{{\"id\":null,\"ok\":false,\"error\":{{\"code\":\"InvalidData\",\"message\":\"Request must be a JSON object\"}}}}"
                )?;
                writer.flush()?;
                continue;
            }
            Err(e) => {
                resp_buf.clear();
                resp_buf.push_str("{\"id\":null,\"ok\":false,\"error\":{\"code\":\"InvalidData\",\"message\":");
                json_escape(&e.to_string(), &mut resp_buf);
                resp_buf.push_str("}}\n");
                writer.write_all(resp_buf.as_bytes())?;
                writer.flush()?;
                continue;
            }
        };

        let id_str = format_id(req.get("id"));
        let (should_close, outcome) = handle_request(&mut db, &req);
        resp_buf.clear();
        match outcome {
            Ok(result_json) => {
                let _ = write!(
                    resp_buf,
                    "{{\"id\":{},\"ok\":true,\"result\":{}}}\n",
                    id_str, result_json
                );
            }
            Err(e) => {
                let _ = write!(
                    resp_buf,
                    "{{\"id\":{},\"ok\":false,\"error\":{{\"code\":\"{}\",\"message\":",
                    id_str,
                    error_code_str(&e)
                );
                json_escape(&e.to_string(), &mut resp_buf);
                resp_buf.push_str("}}\n");
            }
        }
        writer.write_all(resp_buf.as_bytes())?;
        writer.flush()?;
        if should_close {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_parser_handles_large_strings_and_validation() {
        let big = "a".repeat(200_000);
        let input = format!("\"{}\"", big);
        let mut p = JsonParser::new(&input);
        match p.parse_value().unwrap() {
            Json::Str(s) => assert_eq!(s.len(), 200_000),
            other => panic!("expected string, got {:?}", other),
        }

        // Control char rejected
        assert!(JsonParser::new("\"abc\ndef\"").parse_value().is_err());
        // Deep nesting rejected
        let deep = "[".repeat(200) + &"]".repeat(200);
        assert!(JsonParser::new(&deep).parse_value().is_err());
        // Out-of-range integer & non-finite float & leading zero rejected
        assert!(JsonParser::new("99999999999999999999999999").parse_value().is_err());
        assert!(JsonParser::new("1e999").parse_value().is_err());
        assert!(JsonParser::new("01").parse_value().is_err());
        assert!(JsonParser::new("1.").parse_value().is_err());
        assert!(JsonParser::new("1e").parse_value().is_err());
    }
}
