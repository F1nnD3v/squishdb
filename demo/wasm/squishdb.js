// SquishDB in WebAssembly.
//
// Loads squishdb.wasm (built for wasm32-wasip1) with a small WASI host whose
// file system lives in memory. The engine uses std::fs, so every file it
// creates (the .sqdb file, its WAL, lock files) is an entry in `MemFS`.
// The module works in browsers and in Node 19+ without extra packages.

const ERRNO = {
  SUCCESS: 0,
  BADF: 8,
  EXIST: 20,
  INVAL: 28,
  ISDIR: 31,
  NOENT: 44,
  NOSYS: 52,
  NOTDIR: 54,
};
const FILETYPE_CHAR = 2;
const FILETYPE_DIR = 3;
const FILETYPE_FILE = 4;
const OFLAG_CREAT = 1;
const OFLAG_DIRECTORY = 2;
const OFLAG_EXCL = 4;
const OFLAG_TRUNC = 8;
const FDFLAG_APPEND = 1;
const ROOT_FD = 3;
const ALL_RIGHTS = 0xffffffffffffffffn;
const MAX_SAFE_BIGINT = BigInt(Number.MAX_SAFE_INTEGER);

function toSafeOffset(val) {
  if (val < 0n || val > MAX_SAFE_BIGINT) return null;
  return Number(val);
}

class ExitError extends Error {
  constructor(code) {
    super(`wasm called proc_exit(${code})`);
    this.code = code;
  }
}

/** Flat in-memory file system. Only the root directory exists. */
export class MemFS {
  constructor() {
    this.files = new Map(); // name -> { data: Uint8Array, size: number, ino: number }
    this.nextIno = 2;
  }

  /** Maps a WASI path to a root file name, or "" for the root itself. */
  static normalize(path) {
    const parts = [];
    for (const p of path.split("/")) {
      if (p === "" || p === ".") continue;
      if (p === "..") {
        parts.pop();
        continue;
      }
      parts.push(p);
    }
    if (parts.length > 1) return null; // shortcut: no subdirectories, add a tree if the engine ever writes into one.
    return parts.length === 0 ? "" : parts[0];
  }

  create(name) {
    const f = { data: new Uint8Array(0), size: 0, ino: this.nextIno++ };
    this.files.set(name, f);
    return f;
  }

  size(path) {
    const key = MemFS.normalize(path);
    if (!key) return 0;
    const f = this.files.get(key);
    return f ? f.size : 0;
  }

  readFile(path) {
    const key = MemFS.normalize(path);
    if (!key) return null;
    const f = this.files.get(key);
    return f ? f.data.slice(0, f.size) : null;
  }

  writeFile(path, bytes) {
    const key = MemFS.normalize(path);
    if (!key) throw new Error(`invalid MemFS file path: ${path}`);
    const f = this.files.get(key) || this.create(key);
    f.data = new Uint8Array(bytes);
    f.size = bytes.length;
  }

  list() {
    return [...this.files.entries()].map(([name, f]) => ({ name, size: f.size }));
  }

  remove(path) {
    const key = MemFS.normalize(path);
    if (key) this.files.delete(key);
  }
}

function resize(file, newSize) {
  if (newSize > file.data.length) {
    let cap = Math.max(file.data.length * 2, 4096);
    while (cap < newSize) cap *= 2;
    const next = new Uint8Array(cap);
    next.set(file.data.subarray(0, file.size));
    file.data = next;
  } else if (newSize < file.size) {
    file.data.fill(0, newSize, file.size);
  }
  file.size = newSize;
}

/** wasi_snapshot_preview1 imports backed by a MemFS. */
function makeWasi(fs, getMemory, log) {
  const fds = new Map(); // fd -> { kind: "dir" } | { kind: "file", name, file, pos, append } | { kind: "out", stream }
  fds.set(0, { kind: "out", stream: null });
  fds.set(1, { kind: "out", stream: "stdout" });
  fds.set(2, { kind: "out", stream: "stderr" });
  fds.set(ROOT_FD, { kind: "dir" });
  let nextFd = ROOT_FD + 1;
  const decoder = new TextDecoder();
  const outBuf = { stdout: "", stderr: "" };

  const view = () => new DataView(getMemory().buffer);
  const bytes = () => new Uint8Array(getMemory().buffer);
  const readPath = (ptr, len) => decoder.decode(bytes().subarray(ptr, ptr + len));

  function iovecs(ptr, len) {
    const v = view();
    const out = [];
    for (let i = 0; i < len; i++) {
      out.push([v.getUint32(ptr + i * 8, true), v.getUint32(ptr + i * 8 + 4, true)]);
    }
    return out;
  }

  function writeFilestat(ptr, filetype, size, ino) {
    const v = view();
    for (let i = 0; i < 64; i += 8) v.setBigUint64(ptr + i, 0n, true);
    v.setBigUint64(ptr + 8, BigInt(ino), true);
    v.setUint8(ptr + 16, filetype);
    v.setBigUint64(ptr + 24, 1n, true);
    v.setBigUint64(ptr + 32, BigInt(size), true);
  }

  function lookup(dirfd, pathPtr, pathLen) {
    if (fds.get(dirfd)?.kind !== "dir") return { err: ERRNO.BADF };
    const name = MemFS.normalize(readPath(pathPtr, pathLen));
    if (name === null) return { err: ERRNO.NOENT };
    return { name };
  }

  return {
    args_get: () => ERRNO.SUCCESS,
    args_sizes_get(argc, bufSize) {
      const v = view();
      v.setUint32(argc, 0, true);
      v.setUint32(bufSize, 0, true);
      return ERRNO.SUCCESS;
    },
    environ_get: () => ERRNO.SUCCESS,
    environ_sizes_get(count, bufSize) {
      const v = view();
      v.setUint32(count, 0, true);
      v.setUint32(bufSize, 0, true);
      return ERRNO.SUCCESS;
    },
    clock_time_get(_id, _precision, out) {
      view().setBigUint64(out, BigInt(Date.now()) * 1000000n, true);
      return ERRNO.SUCCESS;
    },
    random_get(ptr, len) {
      const mem = bytes();
      for (let off = 0; off < len; off += 65536) {
        globalThis.crypto.getRandomValues(mem.subarray(ptr + off, ptr + Math.min(len, off + 65536)));
      }
      return ERRNO.SUCCESS;
    },
    proc_exit(code) {
      throw new ExitError(code);
    },
    sched_yield: () => ERRNO.SUCCESS,

    fd_prestat_get(fd, buf) {
      if (fd !== ROOT_FD) return ERRNO.BADF;
      const v = view();
      v.setUint8(buf, 0);
      v.setUint32(buf + 4, 1, true);
      return ERRNO.SUCCESS;
    },
    fd_prestat_dir_name(fd, ptr, len) {
      if (fd !== ROOT_FD) return ERRNO.BADF;
      if (len < 1) return ERRNO.INVAL;
      bytes()[ptr] = 0x2f; // "/"
      return ERRNO.SUCCESS;
    },
    fd_fdstat_get(fd, buf) {
      const e = fds.get(fd);
      if (!e) return ERRNO.BADF;
      const v = view();
      const type = e.kind === "dir" ? FILETYPE_DIR : e.kind === "file" ? FILETYPE_FILE : FILETYPE_CHAR;
      v.setUint8(buf, type);
      v.setUint16(buf + 2, e.append ? FDFLAG_APPEND : 0, true);
      v.setBigUint64(buf + 8, ALL_RIGHTS, true);
      v.setBigUint64(buf + 16, ALL_RIGHTS, true);
      return ERRNO.SUCCESS;
    },
    fd_fdstat_set_flags: () => ERRNO.SUCCESS,
    fd_filestat_get(fd, buf) {
      const e = fds.get(fd);
      if (!e) return ERRNO.BADF;
      if (e.kind === "file") writeFilestat(buf, FILETYPE_FILE, e.file.size, e.file.ino);
      else if (e.kind === "dir") writeFilestat(buf, FILETYPE_DIR, 0, 1);
      else writeFilestat(buf, FILETYPE_CHAR, 0, 0);
      return ERRNO.SUCCESS;
    },
    fd_filestat_set_size(fd, size) {
      const e = fds.get(fd);
      if (!e || e.kind !== "file") return ERRNO.BADF;
      const n = toSafeOffset(size);
      if (n === null) return ERRNO.INVAL;
      resize(e.file, n);
      return ERRNO.SUCCESS;
    },
    fd_sync: (fd) => (fds.has(fd) ? ERRNO.SUCCESS : ERRNO.BADF),
    fd_datasync: (fd) => (fds.has(fd) ? ERRNO.SUCCESS : ERRNO.BADF),
    fd_close(fd) {
      if (!fds.has(fd) || fd === ROOT_FD) return ERRNO.BADF;
      fds.delete(fd);
      return ERRNO.SUCCESS;
    },
    fd_seek(fd, offset, whence, out) {
      const e = fds.get(fd);
      if (!e) return ERRNO.BADF;
      if (e.kind !== "file") return e.kind === "dir" ? ERRNO.ISDIR : 70; // ESPIPE
      const base = whence === 0 ? 0 : whence === 1 ? e.pos : whence === 2 ? e.file.size : -1;
      if (base < 0) return ERRNO.INVAL;
      const next = BigInt(base) + offset;
      if (next < 0n || next > MAX_SAFE_BIGINT) return ERRNO.INVAL;
      e.pos = Number(next);
      view().setBigUint64(out, next, true);
      return ERRNO.SUCCESS;
    },
    fd_tell(fd, out) {
      const e = fds.get(fd);
      if (!e || e.kind !== "file") return ERRNO.BADF;
      view().setBigUint64(out, BigInt(e.pos), true);
      return ERRNO.SUCCESS;
    },
    fd_read(fd, iovs, iovsLen, nread) {
      const e = fds.get(fd);
      if (!e) return ERRNO.BADF;
      if (e.kind === "dir") return ERRNO.ISDIR;
      let total = 0;
      if (e.kind === "file") {
        const mem = bytes();
        for (const [ptr, len] of iovecs(iovs, iovsLen)) {
          const n = Math.max(0, Math.min(len, e.file.size - e.pos));
          mem.set(e.file.data.subarray(e.pos, e.pos + n), ptr);
          e.pos += n;
          total += n;
          if (n < len) break;
        }
      }
      view().setUint32(nread, total, true);
      return ERRNO.SUCCESS;
    },
    fd_pread(fd, iovs, iovsLen, offset, nread) {
      const e = fds.get(fd);
      if (!e || e.kind !== "file") return ERRNO.BADF;
      let pos = toSafeOffset(offset);
      if (pos === null) return ERRNO.INVAL;
      let total = 0;
      const mem = bytes();
      for (const [ptr, len] of iovecs(iovs, iovsLen)) {
        const n = Math.max(0, Math.min(len, e.file.size - pos));
        mem.set(e.file.data.subarray(pos, pos + n), ptr);
        pos += n;
        total += n;
        if (n < len) break;
      }
      view().setUint32(nread, total, true);
      return ERRNO.SUCCESS;
    },
    fd_write(fd, iovs, iovsLen, nwritten) {
      const e = fds.get(fd);
      if (!e) return ERRNO.BADF;
      if (e.kind === "dir") return ERRNO.ISDIR;
      const mem = bytes();
      const vecs = iovecs(iovs, iovsLen);
      let total = 0;
      if (e.kind === "out") {
        for (const [ptr, len] of vecs) {
          total += len;
          if (!e.stream) continue;
          outBuf[e.stream] += decoder.decode(mem.subarray(ptr, ptr + len));
          let nl;
          while ((nl = outBuf[e.stream].indexOf("\n")) >= 0) {
            log(e.stream, outBuf[e.stream].slice(0, nl));
            outBuf[e.stream] = outBuf[e.stream].slice(nl + 1);
          }
        }
      } else {
        if (e.append) e.pos = e.file.size;
        for (const [ptr, len] of vecs) {
          if (len === 0) continue;
          const end = e.pos + len;
          if (end > Number.MAX_SAFE_INTEGER) return ERRNO.INVAL;
          if (end > e.file.size) resize(e.file, end);
          e.file.data.set(mem.subarray(ptr, ptr + len), e.pos);
          e.pos = end;
          total += len;
        }
      }
      view().setUint32(nwritten, total, true);
      return ERRNO.SUCCESS;
    },
    fd_pwrite(fd, iovs, iovsLen, offset, nwritten) {
      const e = fds.get(fd);
      if (!e || e.kind !== "file") return ERRNO.BADF;
      let pos = toSafeOffset(offset);
      if (pos === null) return ERRNO.INVAL;
      const mem = bytes();
      let total = 0;
      for (const [ptr, len] of iovecs(iovs, iovsLen)) {
        if (len === 0) continue;
        const end = pos + len;
        if (end > Number.MAX_SAFE_INTEGER) return ERRNO.INVAL;
        if (end > e.file.size) resize(e.file, end);
        e.file.data.set(mem.subarray(ptr, ptr + len), pos);
        pos = end;
        total += len;
      }
      view().setUint32(nwritten, total, true);
      return ERRNO.SUCCESS;
    },
    fd_readdir: () => ERRNO.NOSYS,

    path_open(dirfd, _dirflags, pathPtr, pathLen, oflags, _rb, _ri, fdflags, fdOut) {
      const { err, name } = lookup(dirfd, pathPtr, pathLen);
      if (err) return err;
      let entry;
      if (name === "") {
        if (oflags & (OFLAG_CREAT | OFLAG_TRUNC)) return ERRNO.ISDIR;
        entry = { kind: "dir" };
      } else {
        if (oflags & OFLAG_DIRECTORY) return ERRNO.NOTDIR;
        let file = fs.files.get(name);
        if (file && oflags & OFLAG_EXCL && oflags & OFLAG_CREAT) return ERRNO.EXIST;
        if (!file) {
          if (!(oflags & OFLAG_CREAT)) return ERRNO.NOENT;
          file = fs.create(name);
        }
        if (oflags & OFLAG_TRUNC) resize(file, 0);
        entry = { kind: "file", name, file, pos: 0, append: (fdflags & FDFLAG_APPEND) !== 0 };
      }
      const fd = nextFd++;
      fds.set(fd, entry);
      view().setUint32(fdOut, fd, true);
      return ERRNO.SUCCESS;
    },
    path_filestat_get(dirfd, _flags, pathPtr, pathLen, buf) {
      const { err, name } = lookup(dirfd, pathPtr, pathLen);
      if (err) return err;
      if (name === "") {
        writeFilestat(buf, FILETYPE_DIR, 0, 1);
        return ERRNO.SUCCESS;
      }
      const file = fs.files.get(name);
      if (!file) return ERRNO.NOENT;
      writeFilestat(buf, FILETYPE_FILE, file.size, file.ino);
      return ERRNO.SUCCESS;
    },
    path_unlink_file(dirfd, pathPtr, pathLen) {
      const { err, name } = lookup(dirfd, pathPtr, pathLen);
      if (err) return err;
      if (name === "") return ERRNO.ISDIR;
      if (!fs.files.has(name)) return ERRNO.NOENT;
      fs.files.delete(name);
      return ERRNO.SUCCESS;
    },
    path_rename(oldFd, oldPtr, oldLen, newFd, newPtr, newLen) {
      const from = lookup(oldFd, oldPtr, oldLen);
      if (from.err) return from.err;
      const to = lookup(newFd, newPtr, newLen);
      if (to.err) return to.err;
      if (from.name === "" || to.name === "") return ERRNO.ISDIR;
      const file = fs.files.get(from.name);
      if (!file) return ERRNO.NOENT;
      fs.files.delete(from.name);
      fs.files.set(to.name, file);
      // Open handles keep pointing at the same file object, as with POSIX rename.
      return ERRNO.SUCCESS;
    },
    path_create_directory: () => ERRNO.NOSYS,
    path_remove_directory: () => ERRNO.NOSYS,
    poll_oneoff: () => ERRNO.NOSYS,
  };
}

const RESULT_ROWS = 0;
const RESULT_AFFECTED = 1;
const TYPE_INTEGER = 1;
const TYPE_REAL = 2;
const TYPE_TEXT = 3;
const TYPE_BLOB = 4;
export const PROFILE = { fast: 0, balanced: 1, max: 2, none: 3 };

export class SquishError extends Error {
  constructor(code, message) {
    super(message || `squishdb error ${code}`);
    this.code = code;
  }
}

/**
 * Loads the engine. `source` is a URL, a Response, or wasm bytes.
 * Returns { fs, open(path, options), version }.
 */
export async function loadSquishDB(source, { log = () => {} } = {}) {
  let memory = null;
  const fs = new MemFS();
  const imports = { wasi_snapshot_preview1: makeWasi(fs, () => memory, log) };
  let instance;
  if (source instanceof ArrayBuffer || ArrayBuffer.isView(source)) {
    ({ instance } = await WebAssembly.instantiate(source, imports));
  } else {
    const resp = typeof source === "string" || source instanceof URL ? await fetch(source) : source;
    if (!resp.ok) throw new Error(`could not load ${resp.url}: HTTP ${resp.status}`);
    ({ instance } = await WebAssembly.instantiate(await resp.arrayBuffer(), imports));
  }
  const x = instance.exports;
  memory = x.memory;
  if (typeof x._initialize === "function") x._initialize();

  const enc = new TextEncoder();
  const dec = new TextDecoder();
  const mem = () => new Uint8Array(memory.buffer);
  const dv = () => new DataView(memory.buffer);

  function cstr(ptr) {
    if (!ptr) return "";
    const m = mem();
    let end = ptr;
    while (end < m.length && m[end] !== 0) end++;
    return dec.decode(m.subarray(ptr, end));
  }

  /** Copies a string into wasm memory as UTF-8 plus NUL. Returns [ptr, byteLen, allocLen]. */
  function putString(s) {
    const b = enc.encode(s);
    const alloc = b.length + 1;
    const p = x.squishdb_wasm_alloc(alloc);
    if (!p) throw new SquishError(5, "wasm allocation failed");
    const m = mem();
    m.set(b, p);
    m[p + b.length] = 0;
    return [p, b.length, alloc];
  }

  function withString(s, fn) {
    const [p, len, alloc] = putString(s);
    try {
      return fn(p, len);
    } finally {
      x.squishdb_wasm_free(p, alloc);
    }
  }

  function lastError() {
    return new SquishError(x.squishdb_last_error_code(), cstr(x.squishdb_last_error()));
  }

  function check(code) {
    if (code !== 0) throw lastError();
  }

  function readValue(res, s, r, c) {
    const t = x.squishdb_result_value_type(res, s, r, c);
    if (t === TYPE_INTEGER) {
      const v = x.squishdb_result_value_int(res, s, r, c);
      return v >= BigInt(Number.MIN_SAFE_INTEGER) && v <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(v) : v;
    }
    if (t === TYPE_REAL) return x.squishdb_result_value_real(res, s, r, c);
    if (t === TYPE_TEXT || t === TYPE_BLOB) {
      const lenPtr = x.squishdb_wasm_alloc(4);
      if (!lenPtr) throw new SquishError(5, "wasm allocation failed");
      try {
        const fn = t === TYPE_TEXT ? x.squishdb_result_value_text : x.squishdb_result_value_blob;
        const p = fn(res, s, r, c, lenPtr);
        const n = dv().getUint32(lenPtr, true);
        const slice = mem().slice(p, p + n);
        return t === TYPE_TEXT ? dec.decode(slice) : slice;
      } finally {
        x.squishdb_wasm_free(lenPtr, 4);
      }
    }
    return null;
  }

  class Database {
    constructor(handle, path) {
      this.handle = handle;
      this.path = path;
    }

    /** Runs one or more SQL statements and returns one entry per statement. */
    exec(sql) {
      const res = withString(sql, (p) => x.squishdb_execute(this.handle, p));
      if (!res) throw lastError();
      try {
        const out = [];
        const n = x.squishdb_results_count(res);
        for (let s = 0; s < n; s++) {
          const kind = x.squishdb_result_kind(res, s);
          if (kind === RESULT_ROWS) {
            const cols = [];
            const nc = x.squishdb_result_column_count(res, s);
            for (let c = 0; c < nc; c++) cols.push(cstr(x.squishdb_result_column_name(res, s, c)));
            const rows = [];
            const nr = x.squishdb_result_row_count(res, s);
            for (let r = 0; r < nr; r++) {
              const row = [];
              for (let c = 0; c < nc; c++) row.push(readValue(res, s, r, c));
              rows.push(row);
            }
            out.push({ kind: "rows", columns: cols, rows });
          } else if (kind === RESULT_AFFECTED) {
            out.push({ kind: "affected", affected: Number(x.squishdb_result_affected(res, s)) });
          } else {
            out.push({ kind: "message", message: cstr(x.squishdb_result_message(res, s)) });
          }
        }
        return out;
      } finally {
        x.squishdb_results_free(res);
      }
    }

    /**
     * Loads rows through the PAX bulk path. `types` holds "INTEGER", "REAL",
     * or "TEXT" per column. null and undefined become SQL NULL.
     */
    bulkInsert(table, types, rows) {
      if (rows.length === 0) return 0;
      const batch = x.squishdb_batch_new(types.length);
      if (!batch) throw lastError();
      try {
        for (const row of rows) {
          for (let c = 0; c < types.length; c++) {
            const v = row[c];
            if (v === null || v === undefined) x.squishdb_batch_push_null(batch);
            else if (types[c] === "INTEGER") x.squishdb_batch_push_int(batch, BigInt(v));
            else if (types[c] === "REAL") x.squishdb_batch_push_real(batch, Number(v));
            else check(withString(String(v), (p, len) => x.squishdb_batch_push_text(batch, p, len)));
          }
        }
        const n = withString(table, (p) => x.squishdb_bulk_insert(this.handle, p, batch));
        if (n < 0n) throw lastError();
        return Number(n);
      } finally {
        x.squishdb_batch_free(batch);
      }
    }

    checkpoint() {
      check(x.squishdb_checkpoint(this.handle));
    }

    vacuum() {
      check(x.squishdb_vacuum(this.handle));
    }

    stats() {
      const p = x.squishdb_stats_json(this.handle);
      if (!p) throw lastError();
      try {
        return JSON.parse(cstr(p));
      } finally {
        x.squishdb_string_free(p);
      }
    }

    close() {
      if (this.handle) x.squishdb_close(this.handle);
      this.handle = 0;
    }
  }

  return {
    fs,
    version: cstr(x.squishdb_version()),
    /** Opens or creates `path` in the in-memory file system. */
    open(path, { profile = "balanced", syncWal = false } = {}) {
      const h = withString(path, (p) =>
        x.squishdb_open_with_options(p, PROFILE[profile] ?? PROFILE.balanced, syncWal ? 1 : 0, 0, 0, 0, 0),
      );
      if (!h) throw lastError();
      return new Database(h, path);
    },
  };
}
