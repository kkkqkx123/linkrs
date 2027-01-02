import { createNativeCallback, ffi, functions } from "./native.js";
import {
  LinkrsError,
  LINKRS_MISMATCH,
  LINKRS_MISUSE,
  LINKRS_NOMEM,
  LINKRS_NOTFOUND,
  LINKRS_OK,
  MisuseError,
  NotFoundError,
  TypeMismatchError,
  raiseForCode,
} from "./errors.js";

function encodeJson(value) {
  if (value === undefined || value === null) {
    return null;
  }
  return JSON.stringify(value);
}

function encodeStr(text) {
  if (text === undefined || text === null) {
    return null;
  }
  return String(text);
}

function takeString(ptr) {
  if (ptr === 0n || ptr === null || ptr === undefined) {
    return "";
  }
  try {
    return ffi.toString(ptr) ?? "";
  } finally {
    functions.linkrs_free_string(ptr);
  }
}

function takeJson(ptr) {
  const text = takeString(ptr);
  if (!text) {
    return null;
  }
  return JSON.parse(text);
}

function peekString(ptr) {
  if (ptr === 0n || ptr === null || ptr === undefined) {
    return "";
  }
  return ffi.toString(ptr) ?? "";
}

function jsonArg(value, fallback = []) {
  if (value === undefined || value === null) {
    return JSON.stringify(fallback);
  }
  if (typeof value === "string") {
    return value;
  }
  return JSON.stringify(value);
}

function readRawBytes(ptr, length) {
  if (typeof ffi.readBytes === "function") {
    return Buffer.from(ffi.readBytes(ptr, length));
  }
  if (typeof ffi.readBuffer === "function") {
    return Buffer.from(ffi.readBuffer(ptr, length));
  }
  throw new LinkrsError(
    "node:ffi runtime cannot read raw memory; migration report fields are unavailable",
    0,
  );
}

function takeMigrationReport(ptr) {
  if (ptr === 0n || ptr === null || ptr === undefined) {
    raiseForCode(1, lastMessage());
  }
  try {
    const raw = readRawBytes(ptr, 32);
    const errorPtr = raw.readBigUInt64LE(24);
    const errors = errorPtr === 0n ? [] : JSON.parse(peekString(errorPtr));
    return {
      success: raw.readUInt8(0) !== 0,
      stepsCompleted: raw.readBigUInt64LE(8),
      rowsMigrated: raw.readBigUInt64LE(16),
      errors,
    };
  } finally {
    functions.linkrs_migration_report_free(ptr);
  }
}

function lastMessage() {
  const buf = Buffer.alloc(4096);
  functions.linkrs_errmsg(buf, buf.length);
  const end = buf.indexOf(0);
  return buf.toString("utf8", 0, end < 0 ? buf.length : end);
}

function outPointer() {
  return Buffer.alloc(8);
}

function readPointer(out) {
  return out.readBigUInt64LE(0);
}

const VALUE_NULL = 0;
const VALUE_BOOL = 1;
const VALUE_INT = 2;
const VALUE_FLOAT = 3;
const VALUE_STRING = 4;
const VALUE_BLOB = 10;
const VALUE_SIZE = 24;

function packValues(params) {
  const buf = Buffer.alloc(VALUE_SIZE * params.length);
  const keepalive = [];
  params.forEach((item, i) => {
    const base = i * VALUE_SIZE;
    if (item === null || item === undefined) {
      buf.writeInt32LE(VALUE_NULL, base);
    } else if (typeof item === "boolean") {
      buf.writeInt32LE(VALUE_BOOL, base);
      buf.writeUInt8(item ? 1 : 0, base + 8);
    } else if (typeof item === "number" && Number.isInteger(item)) {
      buf.writeInt32LE(VALUE_INT, base);
      buf.writeBigInt64LE(BigInt(item), base + 8);
    } else if (typeof item === "number") {
      buf.writeInt32LE(VALUE_FLOAT, base);
      buf.writeDoubleLE(item, base + 8);
    } else if (typeof item === "string") {
      const raw = Buffer.from(item, "utf8");
      keepalive.push(raw);
      buf.writeInt32LE(VALUE_STRING, base);
      buf.writeBigUInt64LE(ffi.getRawPointer(raw), base + 8);
      buf.writeBigUInt64LE(BigInt(raw.length), base + 16);
    } else if (typeof item === "bigint") {
      buf.writeInt32LE(VALUE_INT, base);
      buf.writeBigInt64LE(item, base + 8);
    } else if (Buffer.isBuffer(item) || item instanceof Uint8Array) {
      const raw = Buffer.from(item);
      keepalive.push(raw);
      buf.writeInt32LE(VALUE_BLOB, base);
      buf.writeBigUInt64LE(ffi.getRawPointer(raw), base + 8);
      buf.writeBigUInt64LE(BigInt(raw.length), base + 16);
    } else {
      throw new MisuseError(`unsupported query parameter type: ${typeof item}`, LINKRS_MISUSE);
    }
  });
  return { buf, keepalive };
}

function encodeJsonText(value) {
  if (typeof value === "string") {
    return value;
  }
  return JSON.stringify(value);
}

function packNamed(params) {
  let entries;
  if (params instanceof Map) {
    entries = [...params.entries()];
  } else if (params !== null && typeof params === "object" && !Array.isArray(params)) {
    entries = Object.entries(params);
  } else {
    throw new MisuseError("named parameters must be an object or Map", LINKRS_MISUSE);
  }
  const names = Buffer.alloc(8 * entries.length);
  const keepalive = [];
  entries.forEach(([name, _value], i) => {
    const raw = Buffer.from(`${String(name)}\0`, "utf8");
    keepalive.push(raw);
    names.writeBigUInt64LE(ffi.getRawPointer(raw), i * 8);
  });
  const packed = packValues(entries.map(([, value]) => value));
  keepalive.push(...packed.keepalive);
  return { names, values: packed.buf, keepalive, count: BigInt(entries.length) };
}

export class Config {
  constructor(handle) {
    this._handle = handle;
    this._closed = false;
  }

  static create() {
    const handle = functions.linkrs_config_new();
    if (handle === 0n) {
      raiseForCode(7, lastMessage());
    }
    return new Config(handle);
  }

  static forFile(path) {
    const handle = functions.linkrs_config_file(String(path));
    if (handle === 0n) {
      raiseForCode(14, lastMessage());
    }
    return new Config(handle);
  }

  static memory() {
    const handle = functions.linkrs_config_memory();
    if (handle === 0n) {
      raiseForCode(7, lastMessage());
    }
    return new Config(handle);
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("config is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  _check(code) {
    raiseForCode(code, lastMessage());
  }

  setCacheSize(sizeMb) {
    this._check(functions.linkrs_config_set_cache_size(this._requireOpen(), Number(sizeMb)));
  }

  setTimeout(timeoutMs) {
    this._check(functions.linkrs_config_set_timeout(this._requireOpen(), Number(timeoutMs)));
  }

  setReadOnly(readOnly) {
    this._check(
      functions.linkrs_config_set_read_only(this._requireOpen(), readOnly ? 1 : 0),
    );
  }

  setCreateIfMissing(create) {
    this._check(
      functions.linkrs_config_set_create_if_missing(this._requireOpen(), create ? 1 : 0),
    );
  }

  setEnableWal(enable) {
    this._check(functions.linkrs_config_set_enable_wal(this._requireOpen(), enable ? 1 : 0));
  }

  setCheckpointOnClose(enable) {
    this._check(
      functions.linkrs_config_set_checkpoint_on_close(this._requireOpen(), enable ? 1 : 0),
    );
  }

  setSyncMode(mode) {
    this._check(functions.linkrs_config_set_sync_mode(this._requireOpen(), Number(mode)));
  }

  setVectorEnabled(enable) {
    this._check(
      functions.linkrs_config_set_vector_enabled(this._requireOpen(), enable ? 1 : 0),
    );
  }

  setVectorLocalDir(directory) {
    this._check(
      functions.linkrs_config_set_vector_local_dir(this._requireOpen(), String(directory)),
    );
  }

  setVectorQdrant(client) {
    this._check(
      functions.linkrs_config_set_vector_qdrant(this._requireOpen(), encodeJsonText(client)),
    );
  }

  isMemory() {
    const flag = functions.linkrs_config_is_memory(this._requireOpen());
    if (flag < 0) {
      raiseForCode(20, lastMessage());
    }
    return flag !== 0;
  }

  getPath() {
    const ptr = functions.linkrs_config_get_path(this._requireOpen());
    if (ptr === 0n) {
      return null;
    }
    return takeString(ptr);
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_config_free(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }
}

export class Result {
  constructor(handle, session) {
    this._handle = handle;
    this._session = session;
    this._closed = false;
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("result is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_result_free(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }

  columnCount() {
    const count = functions.linkrs_column_count(this._requireOpen());
    if (count < 0) {
      raiseForCode(1, lastMessage());
    }
    return count;
  }

  rowCount() {
    const count = functions.linkrs_row_count(this._requireOpen());
    if (count < 0) {
      raiseForCode(1, lastMessage());
    }
    return count;
  }

  columnNames() {
    const handle = this._requireOpen();
    const names = [];
    for (let i = 0; i < this.columnCount(); i += 1) {
      const ptr = functions.linkrs_column_name(handle, i);
      if (ptr === 0n) {
        raiseForCode(1, lastMessage());
      }
      names.push(takeString(ptr));
    }
    return names;
  }

  columnType(index) {
    return functions.linkrs_column_type(this._requireOpen(), Number(index));
  }

  columnTypes() {
    const handle = this._requireOpen();
    const count = functions.linkrs_column_count(handle);
    if (count < 0) {
      raiseForCode(1, lastMessage());
    }
    const types = [];
    for (let i = 0; i < count; i += 1) {
      types.push(functions.linkrs_column_type(handle, i));
    }
    return types;
  }

  executionTimeMs() {
    const out = Buffer.alloc(8);
    this._session._check(
      functions.linkrs_result_execution_time_ms(this._requireOpen(), out),
    );
    return out.readBigUInt64LE(0);
  }

  rowsScanned() {
    const out = Buffer.alloc(8);
    this._session._check(functions.linkrs_result_rows_scanned(this._requireOpen(), out));
    return out.readBigUInt64LE(0);
  }

  rows() {
    // The engine wraps the payload as a {columns, rows, metadata}
    // envelope; the row list is returned. Cell values keep their tagged
    // serde shape ({String: ...}, {BigInt: ...}).
    const out = outPointer();
    this._session._check(functions.linkrs_result_to_json(this._requireOpen(), out));
    const data = takeJson(readPointer(out));
    if (data !== null && typeof data === "object" && Array.isArray(data.rows)) {
      return data.rows;
    }
    return data;
  }

  row(index) {
    const out = outPointer();
    this._session._check(functions.linkrs_row_to_json(this._requireOpen(), index, out));
    return takeJson(readPointer(out));
  }

  _requireRow(row) {
    const r = Number(row);
    const count = this.rowCount();
    if (!Number.isInteger(r) || r < 0 || r >= count) {
      throw new NotFoundError(`row index out of range: ${row}`, LINKRS_NOTFOUND);
    }
    return r;
  }

  _requireColumnName(row, col) {
    const r = this._requireRow(row);
    const name = String(col);
    if (!this.columnNames().includes(name)) {
      throw new NotFoundError(`unknown column: ${name}`, LINKRS_NOTFOUND);
    }
    return [r, name];
  }

  _requireColumnIndex(row, index) {
    const r = this._requireRow(row);
    const i = Number(index);
    if (!Number.isInteger(i) || i < 0 || i >= this.columnCount()) {
      throw new NotFoundError(`column index out of range: ${index}`, LINKRS_NOTFOUND);
    }
    return [r, i];
  }

  cellIsNull(row, col) {
    const [r, c] = this._requireColumnIndex(row, col);
    const flag = functions.linkrs_cell_is_null(this._requireOpen(), r, c);
    if (flag < 0) {
      throw new MisuseError("cell index out of range", LINKRS_MISUSE);
    }
    return flag === 1;
  }

  getInt(row, col) {
    const [r, name] = this._requireColumnName(row, col);
    const out = Buffer.alloc(8);
    this._session._check(functions.linkrs_get_int(this._requireOpen(), r, name, out));
    return out.readBigInt64LE(0);
  }

  getIntByIndex(row, index) {
    const [r, i] = this._requireColumnIndex(row, index);
    const out = Buffer.alloc(8);
    this._session._check(functions.linkrs_get_int_by_index(this._requireOpen(), r, i, out));
    return out.readBigInt64LE(0);
  }

  getFloat(row, col) {
    const [r, name] = this._requireColumnName(row, col);
    const out = Buffer.alloc(8);
    this._session._check(functions.linkrs_get_float(this._requireOpen(), r, name, out));
    return out.readDoubleLE(0);
  }

  getFloatByIndex(row, index) {
    const [r, i] = this._requireColumnIndex(row, index);
    const out = Buffer.alloc(8);
    this._session._check(functions.linkrs_get_float_by_index(this._requireOpen(), r, i, out));
    return out.readDoubleLE(0);
  }

  getBool(row, col) {
    const [r, name] = this._requireColumnName(row, col);
    const out = Buffer.alloc(1);
    this._session._check(functions.linkrs_get_bool(this._requireOpen(), r, name, out));
    return out.readUInt8(0) !== 0;
  }

  getBoolByIndex(row, index) {
    const [r, i] = this._requireColumnIndex(row, index);
    const out = Buffer.alloc(1);
    this._session._check(functions.linkrs_get_bool_by_index(this._requireOpen(), r, i, out));
    return out.readUInt8(0) !== 0;
  }

  getString(row, col) {
    const [r, name] = this._requireColumnName(row, col);
    const len = Buffer.alloc(4);
    const ptr = functions.linkrs_get_string(this._requireOpen(), r, name, len);
    if (ptr === 0n || ptr === null || ptr === undefined) {
      throw new TypeMismatchError("cell is not a string", LINKRS_MISMATCH);
    }
    return takeString(ptr);
  }

  getStringByIndex(row, index) {
    const [r, i] = this._requireColumnIndex(row, index);
    const len = Buffer.alloc(4);
    const ptr = functions.linkrs_get_string_by_index(this._requireOpen(), r, i, len);
    if (ptr === 0n || ptr === null || ptr === undefined) {
      throw new TypeMismatchError("cell is not a string", LINKRS_MISMATCH);
    }
    return takeString(ptr);
  }

  getBlob(row, col) {
    const [r, name] = this._requireColumnName(row, col);
    const len = Buffer.alloc(4);
    const ptr = functions.linkrs_get_blob(this._requireOpen(), r, name, len);
    const size = len.readInt32LE(0);
    if (size < 0 || ptr === 0n || ptr === null || ptr === undefined) {
      throw new TypeMismatchError("cell is not a blob", LINKRS_MISMATCH);
    }
    return size === 0 ? Buffer.alloc(0) : readRawBytes(ptr, size);
  }

  getBlobByIndex(row, index) {
    const [r, i] = this._requireColumnIndex(row, index);
    const len = Buffer.alloc(4);
    const ptr = functions.linkrs_get_blob_by_index(this._requireOpen(), r, i, len);
    const size = len.readInt32LE(0);
    if (size < 0 || ptr === 0n || ptr === null || ptr === undefined) {
      throw new TypeMismatchError("cell is not a blob", LINKRS_MISMATCH);
    }
    return size === 0 ? Buffer.alloc(0) : readRawBytes(ptr, size);
  }
}

export class Transaction {
  constructor(handle, session) {
    this._handle = handle;
    this._session = session;
    this._closed = false;
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("transaction is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_txn_free(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }

  execute(query) {
    const out = outPointer();
    this._session._check(functions.linkrs_txn_execute(this._requireOpen(), String(query), out));
    return new Result(readPointer(out), this._session);
  }

  executeParams(query, params = []) {
    const items = [...params];
    if (items.length === 0) {
      return this.execute(query);
    }
    const { buf, keepalive } = packValues(items);
    const out = outPointer();
    try {
      this._session._check(
        functions.linkrs_txn_execute_params(
          this._requireOpen(), String(query), buf, BigInt(items.length), out,
        ),
      );
    } finally {
      void keepalive;
    }
    return new Result(readPointer(out), this._session);
  }

  executeNamedParams(query, params = {}) {
    const packed = packNamed(params);
    if (packed.count === 0n) {
      return this.execute(query);
    }
    const out = outPointer();
    this._session._check(
      functions.linkrs_txn_execute_named_params(
        this._requireOpen(), String(query), packed.names, packed.values, packed.count, out,
      ),
    );
    return new Result(readPointer(out), this._session);
  }

  executeWithVariables(query, params = {}, variables = {}) {
    const packedParams = packNamed(params ?? {});
    const packedVars = packNamed(variables ?? {});
    if (packedParams.count === 0n && packedVars.count === 0n) {
      return this.execute(query);
    }
    const out = outPointer();
    this._session._check(
      functions.linkrs_txn_execute_with_variables(
        this._requireOpen(), String(query),
        packedParams.names, packedParams.values, packedParams.count,
        packedVars.names, packedVars.values, packedVars.count,
        out,
      ),
    );
    return new Result(readPointer(out), this._session);
  }

  commit() {
    this._session._check(functions.linkrs_txn_commit(this._requireOpen()));
  }

  rollback() {
    this._session._check(functions.linkrs_txn_rollback(this._requireOpen()));
  }

  savepoint(name) {
    const id = functions.linkrs_txn_savepoint(this._requireOpen(), String(name));
    if (id < 0n) {
      raiseForCode(1, lastMessage());
    }
    return id;
  }

  releaseSavepoint(id) {
    this._session._check(functions.linkrs_txn_release_savepoint(this._requireOpen(), BigInt(id)));
  }

  rollbackToSavepoint(id) {
    this._session._check(
      functions.linkrs_txn_rollback_to_savepoint(this._requireOpen(), BigInt(id)),
    );
  }

  info() {
    const out = outPointer();
    this._session._check(functions.linkrs_txn_info(this._requireOpen(), out));
    return takeJson(readPointer(out));
  }

  listSavepoints() {
    const out = outPointer();
    this._session._check(functions.linkrs_txn_list_savepoints(this._requireOpen(), out));
    return takeJson(readPointer(out));
  }

  findSavepoint(name) {
    return functions.linkrs_txn_find_savepoint(this._requireOpen(), String(name));
  }
}

export class Batch {
  constructor(handle, session) {
    this._handle = handle;
    this._session = session;
    this._closed = false;
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("batch is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_batch_free(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }

  addVertex(vid, tag) {
    const packed = packValues([vid]);
    try {
      this._session._check(
        functions.linkrs_batch_add_vertex(
          this._requireOpen(), packed.buf, String(tag),
        ),
      );
    } finally {
      void packed.keepalive;
    }
  }

  addVertices(vids, tag) {
    const items = [...vids];
    const packed = packValues(items);
    try {
      this._session._check(
        functions.linkrs_batch_add_vertices(
          this._requireOpen(), packed.buf, BigInt(items.length), String(tag),
        ),
      );
    } finally {
      void packed.keepalive;
    }
  }

  addEdge(srcVid, dstVid, edgeType) {
    const src = packValues([srcVid]);
    const dst = packValues([dstVid]);
    try {
      this._session._check(
        functions.linkrs_batch_add_edge(
          this._requireOpen(), src.buf, dst.buf, String(edgeType),
        ),
      );
    } finally {
      void src.keepalive;
      void dst.keepalive;
    }
  }

  addEdges(edges, edgeType) {
    const pairs = [...edges];
    const src = packValues(pairs.map((pair) => pair[0]));
    const dst = packValues(pairs.map((pair) => pair[1]));
    try {
      this._session._check(
        functions.linkrs_batch_add_edges(
          this._requireOpen(), src.buf, dst.buf, BigInt(pairs.length), String(edgeType),
        ),
      );
    } finally {
      void src.keepalive;
      void dst.keepalive;
    }
  }

  execute() {
    this._session._check(functions.linkrs_batch_execute(this._requireOpen()));
  }

  verticesInserted() {
    const out = Buffer.alloc(4);
    this._session._check(
      functions.linkrs_batch_vertices_inserted(this._requireOpen(), out),
    );
    return out.readInt32LE(0);
  }

  edgesInserted() {
    const out = Buffer.alloc(4);
    this._session._check(
      functions.linkrs_batch_edges_inserted(this._requireOpen(), out),
    );
    return out.readInt32LE(0);
  }

  bufferedVertices() {
    const count = functions.linkrs_batch_buffered_vertices(this._requireOpen());
    if (count < 0) {
      raiseForCode(1, lastMessage());
    }
    return count;
  }

  bufferedEdges() {
    const count = functions.linkrs_batch_buffered_edges(this._requireOpen());
    if (count < 0) {
      raiseForCode(1, lastMessage());
    }
    return count;
  }

  result() {
    const out = outPointer();
    this._session._check(functions.linkrs_batch_result_json(this._requireOpen(), out));
    return takeJson(readPointer(out));
  }
}

export class Statement {
  constructor(handle, session) {
    this._handle = handle;
    this._session = session;
    this._closed = false;
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("statement is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_stmt_free(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }

  bind(name, value) {
    const packed = packValues([value]);
    try {
      this._session._check(
        functions.linkrs_stmt_bind(this._requireOpen(), String(name), packed.buf),
      );
    } finally {
      void packed.keepalive;
    }
  }

  bindMany(params) {
    const packed = packNamed(params);
    if (packed.count === 0n) {
      return;
    }
    try {
      this._session._check(
        functions.linkrs_stmt_bind_many(
          this._requireOpen(), packed.names, packed.values, packed.count,
        ),
      );
    } finally {
      void packed.keepalive;
    }
  }

  clearBindings() {
    this._session._check(functions.linkrs_stmt_clear_bindings(this._requireOpen()));
  }

  reset() {
    this._session._check(functions.linkrs_stmt_reset(this._requireOpen()));
  }

  execute() {
    const out = outPointer();
    this._session._check(functions.linkrs_stmt_execute(this._requireOpen(), out));
    return new Result(readPointer(out), this._session);
  }

  executeUpdate() {
    const out = Buffer.alloc(8);
    this._session._check(functions.linkrs_stmt_execute_update(this._requireOpen(), out));
    return out.readBigUInt64LE(0);
  }

  paramCount() {
    const out = Buffer.alloc(4);
    this._session._check(functions.linkrs_stmt_param_count(this._requireOpen(), out));
    return out.readInt32LE(0);
  }

  paramName(index) {
    const ptr = functions.linkrs_stmt_param_name(this._requireOpen(), Number(index));
    if (ptr === 0n || ptr === null || ptr === undefined) {
      return null;
    }
    return takeString(ptr);
  }

  paramNames() {
    const names = [];
    const count = this.paramCount();
    for (let i = 0; i < count; i += 1) {
      names.push(this.paramName(i));
    }
    return names;
  }

  executeRepeated(batches) {
    const out = Buffer.alloc(8);
    this._session._check(
      functions.linkrs_stmt_execute_repeated(
        this._requireOpen(), encodeJsonText(batches), out,
      ),
    );
    return out.readBigUInt64LE(0);
  }

  query() {
    const ptr = functions.linkrs_stmt_query(this._requireOpen());
    if (ptr === 0n || ptr === null || ptr === undefined) {
      raiseForCode(1, lastMessage());
    }
    return takeString(ptr);
  }
}

export class BusyHandler {
  constructor(timeoutMs) {
    const handle = functions.linkrs_busy_handler_create(Number(timeoutMs));
    if (handle === 0n || handle === null || handle === undefined) {
      raiseForCode(LINKRS_NOMEM, lastMessage());
    }
    this._handle = handle;
    this._closed = false;
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("busy handler is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_busy_handler_free(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }

  handle() {
    return functions.linkrs_busy_handler_handle(this._requireOpen()) !== 0;
  }

  isTimeout() {
    return functions.linkrs_busy_handler_is_timeout(this._requireOpen()) !== 0;
  }

  retryCount() {
    return Number(functions.linkrs_busy_handler_retry_count(this._requireOpen()));
  }

  elapsedMs() {
    return functions.linkrs_busy_handler_elapsed_ms(this._requireOpen());
  }

  reset() {
    const code = functions.linkrs_busy_handler_reset(this._requireOpen());
    if (code !== LINKRS_OK) {
      raiseForCode(code, lastMessage());
    }
  }
}

export class FunctionContext {
  constructor(handle) {
    this._handle = handle;
    this._resultSet = false;
    this._errorSet = false;
  }

  argCount() {
    return functions.linkrs_context_arg_count(this._handle);
  }

  resultType() {
    return functions.linkrs_context_result_type(this._handle);
  }

  userData() {
    const ptr = functions.linkrs_context_user_data(this._handle);
    return ptr === 0n || ptr === null || ptr === undefined ? 0n : ptr;
  }

  arg(index) {
    const ptr = functions.linkrs_context_get_arg(this._handle, Number(index));
    if (ptr === 0n || ptr === null || ptr === undefined) {
      return null;
    }
    const raw = readRawBytes(ptr, 24);
    const type = raw.readInt32LE(0);
    if (type === VALUE_NULL) {
      return null;
    }
    if (type === VALUE_BOOL) {
      return raw.readUInt8(8) !== 0;
    }
    if (type === VALUE_INT) {
      return raw.readBigInt64LE(8);
    }
    if (type === VALUE_FLOAT) {
      return raw.readDoubleLE(8);
    }
    if (type === VALUE_STRING) {
      const dataPtr = raw.readBigUInt64LE(8);
      const length = Number(raw.readBigUInt64LE(16));
      if (length === 0 || dataPtr === 0n) {
        return "";
      }
      return readRawBytes(dataPtr, length).toString("utf8");
    }
    if (type === VALUE_BLOB) {
      const dataPtr = raw.readBigUInt64LE(8);
      const length = Number(raw.readBigUInt64LE(16));
      if (length === 0 || dataPtr === 0n) {
        return Buffer.alloc(0);
      }
      return readRawBytes(dataPtr, length);
    }
    throw new MisuseError(`unsupported callback argument type: ${type}`, LINKRS_MISUSE);
  }

  args() {
    const values = [];
    const count = this.argCount();
    for (let i = 0; i < count; i += 1) {
      values.push(this.arg(i));
    }
    return values;
  }

  setResult(value) {
    const { buf, keepalive } = packValues([value]);
    void keepalive;
    const code = functions.linkrs_context_set_result(this._handle, buf);
    if (code !== LINKRS_OK) {
      raiseForCode(code, lastMessage());
    }
    this._resultSet = true;
  }

  setError(message) {
    const code = functions.linkrs_context_set_error(this._handle, String(message));
    if (code !== LINKRS_OK) {
      raiseForCode(code, lastMessage());
    }
    this._errorSet = true;
  }
}

export class Session {
  constructor(handle, database) {
    this._handle = handle;
    this._database = database;
    this._closed = false;
    this._callbacks = new Map();
    this._hookCallbacks = new Map();
    this._callbackSeq = 1;
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("session is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_session_close(this._handle);
    this._handle = null;
    this._closed = true;
    this._callbacks.clear();
    this._hookCallbacks.clear();
  }

  _newCallbackToken() {
    const token = this._callbackSeq;
    this._callbackSeq += 1;
    return token;
  }

  _makeDestroyCallback(token) {
    return createNativeCallback({ arguments: ["pointer"], return: "void" }, () => {
      const entry = this._callbacks.get(token);
      if (!entry) {
        return;
      }
      this._callbacks.delete(token);
      if (typeof entry.destroy === "function") {
        try {
          entry.destroy();
        } catch {
          // Destruction callbacks must not throw into native code.
        }
      }
    });
  }

  createFunction(name, argc, callback, destroy = null) {
    this._requireOpen();
    if (typeof callback !== "function") {
      throw new MisuseError("callback must be a function", LINKRS_MISUSE);
    }
    if (destroy !== null && typeof destroy !== "function") {
      throw new MisuseError("destroy must be a function", LINKRS_MISUSE);
    }
    const token = this._newCallbackToken();
    const scalar = createNativeCallback(
      { arguments: ["pointer", "int32", "pointer"], return: "void" },
      (ctx) => {
        const context = new FunctionContext(ctx);
        try {
          const result = callback(context, context.args());
          if (!context._resultSet && !context._errorSet) {
            context.setResult(result);
          }
        } catch (error) {
          context.setError(String(error?.message ?? error));
        }
      },
    );
    const destroyCb = this._makeDestroyCallback(token);
    this._callbacks.set(token, {
      scalar,
      destroyCb,
      destroy,
    });
    const code = functions.linkrs_create_function(
      this._handle, String(name), Number(argc), null, scalar.pointer, destroyCb.pointer,
    );
    if (code !== LINKRS_OK) {
      this._callbacks.delete(token);
      this._check(code);
    }
  }

  createAggregate(name, argc, step, final, destroy = null) {
    this._requireOpen();
    if (typeof step !== "function" || typeof final !== "function") {
      throw new MisuseError("step and final must be functions", LINKRS_MISUSE);
    }
    if (destroy !== null && typeof destroy !== "function") {
      throw new MisuseError("destroy must be a function", LINKRS_MISUSE);
    }
    const token = this._newCallbackToken();
    const stepCb = createNativeCallback(
      { arguments: ["pointer", "int32", "pointer"], return: "void" },
      (ctx) => {
        const context = new FunctionContext(ctx);
        try {
          step(context, context.args());
        } catch (error) {
          context.setError(String(error?.message ?? error));
        }
      },
    );
    const finalCb = createNativeCallback(
      { arguments: ["pointer"], return: "void" },
      (ctx) => {
        const context = new FunctionContext(ctx);
        try {
          const result = final(context);
          if (!context._resultSet && !context._errorSet) {
            context.setResult(result);
          }
        } catch (error) {
          context.setError(String(error?.message ?? error));
        }
      },
    );
    const destroyCb = this._makeDestroyCallback(token);
    this._callbacks.set(token, {
      stepCb,
      finalCb,
      destroyCb,
      destroy,
    });
    const code = functions.linkrs_create_aggregate(
      this._handle, String(name), Number(argc), null, stepCb.pointer, finalCb.pointer,
      destroyCb.pointer,
    );
    if (code !== LINKRS_OK) {
      this._callbacks.delete(token);
      this._check(code);
    }
  }

  deleteFunction(name) {
    this._requireOpen();
    this._check(functions.linkrs_delete_function(this._handle, String(name)));
  }

  setTrace(callback) {
    this._requireOpen();
    if (callback === null || callback === undefined) {
      this._check(functions.linkrs_trace(this._handle, null, null));
      this._hookCallbacks.delete("trace");
      return;
    }
    const cb = createNativeCallback(
      { arguments: ["pointer", "pointer"], return: "void" },
      (sqlPtr) => {
        try {
          const sql = sqlPtr === 0n || sqlPtr === null || sqlPtr === undefined
            ? "" : (ffi.toString(sqlPtr) ?? "");
          callback(sql);
        } catch {
          // Trace callbacks must not affect query execution.
        }
      },
    );
    this._check(functions.linkrs_trace(this._handle, cb.pointer, null));
    this._hookCallbacks.set("trace", cb);
  }

  setCommitHook(callback) {
    this._requireOpen();
    if (callback === null || callback === undefined) {
      functions.linkrs_commit_hook(this._handle, null, null);
      this._hookCallbacks.delete("commit");
      return;
    }
    const cb = createNativeCallback(
      { arguments: ["pointer"], return: "int32" },
      () => {
        try {
          return callback() ? 1 : 0;
        } catch {
          return 1;
        }
      },
    );
    functions.linkrs_commit_hook(this._handle, cb.pointer, null);
    this._hookCallbacks.set("commit", cb);
  }

  setRollbackHook(callback) {
    this._requireOpen();
    if (callback === null || callback === undefined) {
      functions.linkrs_rollback_hook(this._handle, null, null);
      this._hookCallbacks.delete("rollback");
      return;
    }
    const cb = createNativeCallback(
      { arguments: ["pointer"], return: "void" },
      () => {
        try {
          callback();
        } catch {
          // Rollback hooks must not throw into native code.
        }
      },
    );
    functions.linkrs_rollback_hook(this._handle, cb.pointer, null);
    this._hookCallbacks.set("rollback", cb);
  }

  setUpdateHook(callback) {
    this._requireOpen();
    if (callback === null || callback === undefined) {
      functions.linkrs_update_hook(this._handle, null, null);
      this._hookCallbacks.delete("update");
      return;
    }
    const cb = createNativeCallback(
      { arguments: ["pointer", "int32", "pointer", "pointer", "int64"], return: "void" },
      (_userData, operation, databasePtr, tablePtr, rowid) => {
        try {
          const database = databasePtr === 0n || databasePtr === null || databasePtr === undefined
            ? null : (ffi.toString(databasePtr) ?? null);
          const table = tablePtr === 0n || tablePtr === null || tablePtr === undefined
            ? null : (ffi.toString(tablePtr) ?? null);
          callback(Number(operation), database, table, BigInt(rowid));
        } catch {
          // Update hooks must not throw into native code.
        }
      },
    );
    functions.linkrs_update_hook(this._handle, cb.pointer, null);
    this._hookCallbacks.set("update", cb);
  }

  [Symbol.dispose]() {
    this.close();
  }

  _check(code) {
    if (code === LINKRS_OK) {
      return;
    }
    const extended = this._closed ? 0 : functions.linkrs_extended_errcode(this._handle);
    const rawOffset = this._closed ? -1 : functions.linkrs_error_offset(this._handle);
    raiseForCode(code, lastMessage(), extended, rawOffset >= 0 ? rawOffset : undefined);
  }

  useSpace(name) {
    this._check(functions.linkrs_session_use_space(this._requireOpen(), encodeStr(name)));
  }

  currentSpace() {
    const ptr = functions.linkrs_session_current_space(this._requireOpen());
    if (ptr === 0n) {
      return null;
    }
    return takeString(ptr);
  }

  execute(query) {
    const out = outPointer();
    this._check(functions.linkrs_execute(this._requireOpen(), String(query), out));
    return new Result(readPointer(out), this);
  }

  executeParams(query, params = []) {
    const items = [...params];
    if (items.length === 0) {
      return this.execute(query);
    }
    const { buf, keepalive } = packValues(items);
    const out = outPointer();
    try {
      this._check(
        functions.linkrs_execute_params(
          this._requireOpen(), String(query), buf, BigInt(items.length), out,
        ),
      );
    } finally {
      void keepalive;
    }
    return new Result(readPointer(out), this);
  }

  validateQuery(query) {
    this._check(functions.linkrs_validate_query(this._requireOpen(), String(query)));
    return true;
  }

  explainQuery(query) {
    const out = outPointer();
    this._check(functions.linkrs_explain_query(this._requireOpen(), String(query), out));
    return new Result(readPointer(out), this);
  }

  statistics() {
    const out = Buffer.alloc(32);
    this._check(functions.linkrs_session_get_statistics(this._requireOpen(), out));
    return {
      lastChanges: out.readBigUInt64LE(0),
      totalChanges: out.readBigUInt64LE(8),
      lastInsertVertexId: out.readBigUInt64LE(16),
      lastInsertEdgeId: out.readBigUInt64LE(24),
    };
  }

  begin() {
    const out = outPointer();
    this._check(functions.linkrs_txn_begin(this._requireOpen(), out));
    return new Transaction(readPointer(out), this);
  }

  beginReadonly() {
    const out = outPointer();
    this._check(functions.linkrs_txn_begin_readonly(this._requireOpen(), out));
    return new Transaction(readPointer(out), this);
  }

  beginWithConfig(config = null) {
    const text = config === null || config === undefined ? null : encodeJsonText(config);
    const out = outPointer();
    this._check(functions.linkrs_txn_begin_with_config(this._requireOpen(), text, out));
    return new Transaction(readPointer(out), this);
  }

  setAutocommit(enabled) {
    this._check(
      functions.linkrs_session_set_autocommit(this._requireOpen(), enabled ? 1 : 0),
    );
  }

  getAutocommit() {
    const raw = functions.linkrs_session_get_autocommit(this._requireOpen());
    return (raw & 1) !== 0;
  }

  busyTimeout(timeoutMs) {
    this._check(functions.linkrs_busy_timeout(this._requireOpen(), Number(timeoutMs)));
  }

  busyTimeoutGet() {
    const value = functions.linkrs_busy_timeout_get(this._requireOpen());
    if (value < 0) {
      raiseForCode(1, lastMessage());
    }
    return value;
  }

  interrupt() {
    this._check(functions.linkrs_connection_interrupt(this._requireOpen()));
  }

  clearInterrupt() {
    this._check(functions.linkrs_connection_clear_interrupt(this._requireOpen()));
  }

  isInterrupted() {
    const flag = functions.linkrs_connection_is_interrupted(this._requireOpen());
    if (flag < 0) {
      raiseForCode(1, lastMessage());
    }
    return flag !== 0;
  }

  changes() {
    return functions.linkrs_session_changes(this._requireOpen());
  }

  totalChanges() {
    return functions.linkrs_session_total_changes(this._requireOpen());
  }

  lastInsertVertexId() {
    const out = Buffer.alloc(8);
    this._check(functions.linkrs_session_last_insert_vertex_id(this._requireOpen(), out));
    return out.readBigUInt64LE(0);
  }

  lastInsertEdgeId() {
    const out = Buffer.alloc(8);
    this._check(functions.linkrs_session_last_insert_edge_id(this._requireOpen(), out));
    return out.readBigUInt64LE(0);
  }

  executeNamedParams(query, params = {}) {
    const packed = packNamed(params);
    if (packed.count === 0n) {
      return this.execute(query);
    }
    const out = outPointer();
    this._check(
      functions.linkrs_execute_named_params(
        this._requireOpen(), String(query), packed.names, packed.values, packed.count, out,
      ),
    );
    return new Result(readPointer(out), this);
  }

  executeWithVariables(query, params = {}, variables = {}) {
    const packedParams = packNamed(params ?? {});
    const packedVars = packNamed(variables ?? {});
    if (packedParams.count === 0n && packedVars.count === 0n) {
      return this.execute(query);
    }
    const out = outPointer();
    this._check(
      functions.linkrs_execute_with_variables(
        this._requireOpen(), String(query),
        packedParams.names, packedParams.values, packedParams.count,
        packedVars.names, packedVars.values, packedVars.count,
        out,
      ),
    );
    return new Result(readPointer(out), this);
  }

  batch(batchSize = 100) {
    const out = outPointer();
    this._check(functions.linkrs_batch_inserter_create(this._requireOpen(), Number(batchSize), out));
    return new Batch(readPointer(out), this);
  }

  prepare(sql) {
    const out = outPointer();
    this._check(functions.linkrs_prepare(this._requireOpen(), String(sql), out));
    return new Statement(readPointer(out), this);
  }

  loadExtension(path) {
    this._check(functions.linkrs_load_extension(this._requireOpen(), String(path)));
  }

  unloadExtension(name) {
    this._check(functions.linkrs_unload_extension(this._requireOpen(), String(name)));
  }

  reloadExtension(name) {
    const out = Buffer.alloc(4);
    this._check(
      functions.linkrs_reload_extension(this._requireOpen(), String(name), out),
    );
    return out.readInt32LE(0) !== 0;
  }

  listExtensions() {
    const out = outPointer();
    this._check(functions.linkrs_list_extensions(this._requireOpen(), out));
    const ptr = readPointer(out);
    if (ptr === 0n) {
      return [];
    }
    return takeJson(ptr);
  }

  installExtension(source) {
    const out = outPointer();
    this._check(
      functions.linkrs_install_extension(this._requireOpen(), String(source), out),
    );
    const ptr = readPointer(out);
    if (ptr === 0n) {
      return null;
    }
    return takeString(ptr);
  }

  setVariable(name, value) {
    const packed = packValues([value]);
    try {
      this._check(
        functions.linkrs_session_set_variable(
          this._requireOpen(), String(name), packed.buf,
        ),
      );
    } finally {
      void packed.keepalive;
    }
  }

  getVariable(name) {
    const out = outPointer();
    this._check(
      functions.linkrs_session_get_variable(this._requireOpen(), String(name), out),
    );
    return takeJson(readPointer(out));
  }

  removeVariable(name) {
    this._check(
      functions.linkrs_session_remove_variable(this._requireOpen(), String(name)),
    );
  }

  variables() {
    const ptr = functions.linkrs_session_variables_snapshot(this._requireOpen());
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  fulltextSearch(tag, field, query, limit = 10) {
    const out = outPointer();
    this._check(
      functions.linkrs_fulltext_search(
        this._requireOpen(), String(tag), String(field), String(query),
        BigInt(limit), out,
      ),
    );
    return takeJson(readPointer(out));
  }

  hybridSearch(
    tag,
    field,
    strategy = "rrf",
    alpha = 0.5,
    rrfK = 0,
    perBranchLimit = 10,
    fusedLimit = 10,
    yieldFields = null,
    queryText = "",
    vector = null,
  ) {
    const out = outPointer();
    this._check(
      functions.linkrs_hybrid_search(
        this._requireOpen(), String(tag), String(field), String(strategy),
        Number(alpha), Number(rrfK), BigInt(perBranchLimit), BigInt(fusedLimit),
        jsonArg(yieldFields, []), String(queryText), jsonArg(vector, []), out,
      ),
    );
    return takeJson(readPointer(out));
  }

  vectorCreateIndex(tag, field, vectorSize, distance = "cosine") {
    const out = outPointer();
    this._check(
      functions.linkrs_vector_create_index(
        this._requireOpen(), String(tag), String(field), BigInt(vectorSize),
        String(distance), out,
      ),
    );
    const collection = readPointer(out);
    if (collection === 0n) {
      return null;
    }
    return takeString(collection);
  }

  vectorDropIndex(tag, field) {
    this._check(
      functions.linkrs_vector_drop_index(
        this._requireOpen(), String(tag), String(field),
      ),
    );
  }

  vectorSearch(tag, field, vector, limit = 10, threshold = -1.0) {
    const out = outPointer();
    this._check(
      functions.linkrs_vector_search(
        this._requireOpen(), String(tag), String(field), jsonArg(vector, []),
        BigInt(limit), Number(threshold), out,
      ),
    );
    return takeJson(readPointer(out));
  }

  exportResultToFile(result, path, format = 0) {
    const out = Buffer.alloc(8);
    this._check(
      functions.linkrs_export_result_to_file(
        this._requireOpen(), result._requireOpen(), String(path), Number(format), out,
      ),
    );
    return out.readBigUInt64LE(0);
  }
}

export class Database {
  constructor(handle) {
    this._handle = handle;
    this._closed = false;
  }

  static open(path) {
    const out = outPointer();
    const code = functions.linkrs_open(String(path), out);
    if (code !== LINKRS_OK) {
      raiseForCode(code, lastMessage());
    }
    return new Database(readPointer(out));
  }

  static openMemory() {
    const out = outPointer();
    const code = functions.linkrs_open_memory(out);
    if (code !== LINKRS_OK) {
      raiseForCode(code, lastMessage());
    }
    return new Database(readPointer(out));
  }

  static openWithConfig(config) {
    if (config.closed) {
      throw new MisuseError("config is closed", LINKRS_MISUSE);
    }
    const out = outPointer();
    const code = functions.linkrs_open_with_config(config._handle, out);
    if (code !== LINKRS_OK) {
      raiseForCode(code, lastMessage());
    }
    return new Database(readPointer(out));
  }

  static libversion() {
    return functions.linkrs_libversion();
  }

  get closed() {
    return this._closed;
  }

  _requireOpen() {
    if (this._closed || this._handle === null) {
      throw new MisuseError("database is closed", LINKRS_MISUSE);
    }
    return this._handle;
  }

  close() {
    if (this._closed || this._handle === null) {
      return;
    }
    functions.linkrs_close(this._handle);
    this._handle = null;
    this._closed = true;
  }

  [Symbol.dispose]() {
    this.close();
  }

  _check(code) {
    raiseForCode(code, lastMessage());
  }

  get lastCode() {
    if (this._closed || this._handle === null) {
      return LINKRS_MISUSE;
    }
    return functions.linkrs_errcode(this._handle);
  }

  get lastMessage() {
    return lastMessage();
  }

  session() {
    const out = outPointer();
    this._check(functions.linkrs_session_create(this._requireOpen(), out));
    return new Session(readPointer(out), this);
  }

  createSpace(name, partitions = 1, replicas = 1, vidType = null, comment = null) {
    this._check(
      functions.linkrs_create_space(
        this._requireOpen(), encodeStr(name), partitions, replicas,
        encodeStr(vidType), encodeStr(comment),
      ),
    );
  }

  dropSpace(name) {
    this._check(functions.linkrs_drop_space(this._requireOpen(), encodeStr(name)));
  }

  listSpaces() {
    const ptr = functions.linkrs_list_spaces(this._requireOpen());
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  getSpace(name) {
    const ptr = functions.linkrs_get_space(this._requireOpen(), encodeStr(name));
    if (ptr === 0n) {
      return null;
    }
    return takeJson(ptr);
  }

  createTag(space, name, properties = null) {
    this._check(
      functions.linkrs_create_tag(
        this._requireOpen(), encodeStr(space), encodeStr(name), encodeJson(properties),
      ),
    );
  }

  dropTag(space, name) {
    this._check(functions.linkrs_drop_tag(this._requireOpen(), encodeStr(space), encodeStr(name)));
  }

  listTags(space) {
    const ptr = functions.linkrs_list_tags(this._requireOpen(), encodeStr(space));
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  getTag(space, name) {
    const ptr = functions.linkrs_get_tag(this._requireOpen(), encodeStr(space), encodeStr(name));
    if (ptr === 0n) {
      return null;
    }
    return takeJson(ptr);
  }

  createEdgeType(space, name, properties = null) {
    this._check(
      functions.linkrs_create_edge_type(
        this._requireOpen(), encodeStr(space), encodeStr(name), encodeJson(properties),
      ),
    );
  }

  dropEdgeType(space, name) {
    this._check(
      functions.linkrs_drop_edge_type(this._requireOpen(), encodeStr(space), encodeStr(name)),
    );
  }

  listEdgeTypes(space) {
    const ptr = functions.linkrs_list_edge_types(this._requireOpen(), encodeStr(space));
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  getEdgeType(space, name) {
    const ptr = functions.linkrs_get_edge_type(
      this._requireOpen(), encodeStr(space), encodeStr(name),
    );
    if (ptr === 0n) {
      return null;
    }
    return takeJson(ptr);
  }

  getConfigValue(section, key) {
    const ptr = functions.linkrs_config_get_value(
      this._requireOpen(), encodeStr(section), encodeStr(key),
    );
    if (ptr === 0n) {
      return null;
    }
    return takeString(ptr);
  }

  updateConfigValue(section, key, value) {
    this._check(
      functions.linkrs_config_update_value(
        this._requireOpen(), encodeStr(section), encodeStr(key), encodeStr(value),
      ),
    );
  }

  resetConfigValue(section, key) {
    this._check(
      functions.linkrs_config_reset_value(
        this._requireOpen(), encodeStr(section), encodeStr(key),
      ),
    );
  }

  bulkUpdateConfig(updates) {
    this._check(
      functions.linkrs_config_bulk_update(this._requireOpen(), encodeJsonText(updates)),
    );
  }

  overview() {
    const ptr = functions.linkrs_database_overview(this._requireOpen());
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  exportToFile(query, path, format = 0) {
    const out = Buffer.alloc(8);
    this._check(
      functions.linkrs_export_to_file(
        this._requireOpen(), String(query), String(path), Number(format), out,
      ),
    );
    return out.readBigUInt64LE(0);
  }

  killTransaction(txnId) {
    this._check(
      functions.linkrs_kill_transaction(this._requireOpen(), BigInt(txnId)),
    );
  }

  transactionCount() {
    const count = functions.linkrs_transaction_count(this._requireOpen());
    if (count < 0) {
      raiseForCode(1, lastMessage());
    }
    return count;
  }

  transactionList() {
    const ptr = functions.linkrs_transaction_list(this._requireOpen());
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  transactionMetrics() {
    const ptr = functions.linkrs_transaction_metrics(this._requireOpen());
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  labelVersionHistory(space, label, isEdge = false) {
    const ptr = functions.linkrs_label_version_history(
      this._requireOpen(), encodeStr(space), encodeStr(label), isEdge ? 1 : 0,
    );
    if (ptr === 0n) {
      return null;
    }
    return takeJson(ptr);
  }

  appliedVersions(space, label, isEdge = false) {
    const ptr = functions.linkrs_applied_versions(
      this._requireOpen(), encodeStr(space), encodeStr(label), isEdge ? 1 : 0,
    );
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  migrationPlan(
    space,
    label,
    isEdge = false,
    fromVersion = 0,
    toVersion = 0,
    expandContract = false,
  ) {
    const ptr = functions.linkrs_migration_plan_json(
      this._requireOpen(), encodeStr(space), encodeStr(label), isEdge ? 1 : 0,
      BigInt(fromVersion), BigInt(toVersion), expandContract ? 1 : 0,
    );
    if (ptr === 0n) {
      raiseForCode(1, lastMessage());
    }
    return takeJson(ptr);
  }

  migrationExecute(plan) {
    const ptr = functions.linkrs_migration_execute(
      this._requireOpen(), encodeJsonText(plan),
    );
    return takeMigrationReport(ptr);
  }

  migrationRollback(plan) {
    const ptr = functions.linkrs_migration_rollback(
      this._requireOpen(), encodeJsonText(plan),
    );
    return takeMigrationReport(ptr);
  }
}
