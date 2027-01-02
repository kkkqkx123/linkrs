"""High-level wrappers over the Linkrs C API.

Lifetime order is enforced by construction: sessions hold their database,
results and transactions hold their session. Closing a parent first
invalidates its children; every class is safe to close more than once.
"""

import ctypes
import json

from . import _native
from . import errors

_lib = _native.lib()

_VALUE_NULL = 0
_VALUE_BOOL = 1
_VALUE_INT = 2
_VALUE_FLOAT = 3
_VALUE_STRING = 4
_VALUE_BLOB = 10


def _encode_str(text):
    if text is None:
        return None
    if isinstance(text, str):
        return text.encode("utf-8")
    return text


def _encode_json(value):
    if value is None:
        return None
    return json.dumps(value).encode("utf-8")


def _take_string(addr):
    if not addr:
        return ""
    try:
        return ctypes.string_at(addr).decode("utf-8")
    finally:
        _lib.linkrs_free_string(addr)


def _take_json(addr):
    return json.loads(_take_string(addr))


def _last_message():
    buffer = ctypes.create_string_buffer(4096)
    _lib.linkrs_errmsg(buffer, len(buffer))
    return buffer.value.decode("utf-8", "replace")


def _pack_values(params):
    """Build a linkrs_value_t array for scalar params.

    Accepts null, bool, int, float, str and bytes-like values; anything
    else raises MisuseError. Buffers backing strings and blobs are kept
    alive by the caller until the native call returns.
    """
    values = (_native.LinkrsValue * len(params))()
    keepalive = []
    for i, item in enumerate(params):
        slot = values[i]
        if item is None:
            slot.type_ = _VALUE_NULL
        elif isinstance(item, bool):
            slot.type_ = _VALUE_BOOL
            slot.data.boolean = item
        elif isinstance(item, int):
            slot.type_ = _VALUE_INT
            slot.data.integer = item
        elif isinstance(item, float):
            slot.type_ = _VALUE_FLOAT
            slot.data.floating = item
        elif isinstance(item, str):
            raw = item.encode("utf-8")
            keepalive.append(raw)
            slot.type_ = _VALUE_STRING
            slot.data.string.data = raw
            slot.data.string.len = len(raw)
        elif isinstance(item, (bytes, bytearray, memoryview)):
            raw = bytes(item)
            keepalive.append(raw)
            slot.type_ = _VALUE_BLOB
            slot.data.blob.data = ctypes.cast(ctypes.c_char_p(raw), ctypes.c_void_p)
            slot.data.blob.len = len(raw)
        else:
            raise errors.MisuseError(
                f"unsupported query parameter type: {type(item).__name__}",
                code=errors.LINKRS_MISUSE,
            )
    return values, keepalive


def _encode_json_text(value):
    """Host JSON document for C entry points taking a JSON string."""
    if isinstance(value, str):
        return value.encode("utf-8")
    return json.dumps(value).encode("utf-8")


def _encode_json_arg(value, default=None):
    """JSON array/object argument with a default when value is None."""
    if value is None:
        value = [] if default is None else default
    if isinstance(value, str):
        return value.encode("utf-8")
    return json.dumps(value).encode("utf-8")


def _take_migration_report(addr):
    """Copy a migration report out of C memory and release it."""
    if not addr:
        raise errors.LinkrsError(_last_message())
    report = addr.contents
    try:
        raw_errors = (
            ctypes.string_at(report.errors_json).decode("utf-8")
            if report.errors_json
            else "[]"
        )
        return {
            "success": bool(report.success),
            "steps_completed": int(report.steps_completed),
            "rows_migrated": int(report.rows_migrated),
            "errors": json.loads(raw_errors),
        }
    finally:
        _lib.linkrs_migration_report_free(addr)


def _pack_named(params):
    """Build parallel name and value arrays from a name->scalar mapping."""
    if not hasattr(params, "items"):
        raise errors.MisuseError(
            "named parameters must be a mapping", code=errors.LINKRS_MISUSE
        )
    items = list(params.items())
    names = (ctypes.c_char_p * len(items))()
    keepalive = []
    for i, (name, _value) in enumerate(items):
        raw = str(name).encode("utf-8")
        keepalive.append(raw)
        names[i] = raw
    values, value_keepalive = _pack_values([value for _name, value in items])
    keepalive.extend(value_keepalive)
    return names, values, keepalive


class Config:
    """Owner of one linkrs_config_t handle."""

    def __init__(self, handle):
        self._handle = handle

    @property
    def closed(self):
        return self._handle is None

    @classmethod
    def new(cls):
        handle = _lib.linkrs_config_new()
        if not handle:
            raise errors.LinkrsError(_last_message(), code=errors.LINKRS_NOMEM)
        return cls(handle)

    @classmethod
    def for_file(cls, path):
        handle = _lib.linkrs_config_file(_encode_str(str(path)))
        if not handle:
            raise errors.LinkrsError(_last_message(), code=errors.LINKRS_CANTOPEN)
        return cls(handle)

    @classmethod
    def memory(cls):
        handle = _lib.linkrs_config_memory()
        if not handle:
            raise errors.LinkrsError(_last_message(), code=errors.LINKRS_NOMEM)
        return cls(handle)

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("config is closed", code=errors.LINKRS_MISUSE)

    def _check(self, code):
        errors.raise_for_code(code, _last_message())

    def set_cache_size(self, size_mb):
        self._check_open()
        self._check(_lib.linkrs_config_set_cache_size(self._handle, int(size_mb)))

    def set_timeout(self, timeout_ms):
        self._check_open()
        self._check(_lib.linkrs_config_set_timeout(self._handle, int(timeout_ms)))

    def set_read_only(self, read_only):
        self._check_open()
        self._check(_lib.linkrs_config_set_read_only(self._handle, int(bool(read_only))))

    def set_create_if_missing(self, create):
        self._check_open()
        self._check(
            _lib.linkrs_config_set_create_if_missing(self._handle, int(bool(create)))
        )

    def set_enable_wal(self, enable):
        self._check_open()
        self._check(_lib.linkrs_config_set_enable_wal(self._handle, int(bool(enable))))

    def set_checkpoint_on_close(self, enable):
        self._check_open()
        self._check(
            _lib.linkrs_config_set_checkpoint_on_close(self._handle, int(bool(enable)))
        )

    def set_sync_mode(self, mode):
        self._check_open()
        self._check(_lib.linkrs_config_set_sync_mode(self._handle, int(mode)))

    def set_vector_enabled(self, enable):
        self._check_open()
        self._check(
            _lib.linkrs_config_set_vector_enabled(self._handle, int(bool(enable)))
        )

    def set_vector_local_dir(self, directory):
        self._check_open()
        self._check(
            _lib.linkrs_config_set_vector_local_dir(self._handle, _encode_str(str(directory)))
        )

    def set_vector_qdrant(self, client):
        self._check_open()
        self._check(
            _lib.linkrs_config_set_vector_qdrant(self._handle, _encode_json_text(client))
        )

    def is_memory(self):
        self._check_open()
        flag = _lib.linkrs_config_is_memory(self._handle)
        if flag < 0:
            raise errors.LinkrsError(_last_message(), code=errors.LINKRS_MISUSE)
        return bool(flag)

    def get_path(self):
        self._check_open()
        addr = _lib.linkrs_config_get_path(self._handle)
        if not addr:
            return None
        return _take_string(addr)

    def close(self):
        if self._handle is not None:
            _lib.linkrs_config_free(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass


class Result:
    """Owner of one linkrs_result_t handle; keeps its session alive."""

    def __init__(self, handle, session):
        self._handle = handle
        self._session = session

    @property
    def closed(self):
        return self._handle is None

    def close(self):
        if self._handle is not None:
            _lib.linkrs_result_free(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("result is closed", code=errors.LINKRS_MISUSE)

    def column_count(self):
        self._check_open()
        count = _lib.linkrs_column_count(self._handle)
        if count < 0:
            raise errors.LinkrsError(_last_message())
        return count

    def row_count(self):
        self._check_open()
        count = _lib.linkrs_row_count(self._handle)
        if count < 0:
            raise errors.LinkrsError(_last_message())
        return count

    def column_names(self):
        self._check_open()
        names = []
        for i in range(self.column_count()):
            addr = _lib.linkrs_column_name(self._handle, i)
            if not addr:
                raise errors.LinkrsError(_last_message())
            names.append(_take_string(addr))
        return names

    def column_type(self, index):
        """Column value type tag from ``linkrs_value_type_t``."""
        self._check_open()
        return _lib.linkrs_column_type(self._handle, int(index))

    def column_types(self):
        self._check_open()
        return [self.column_type(i) for i in range(self.column_count())]

    def execution_time_ms(self):
        self._check_open()
        out = ctypes.c_uint64()
        self._session._check(
            _lib.linkrs_result_execution_time_ms(self._handle, ctypes.byref(out))
        )
        return out.value

    def rows_scanned(self):
        self._check_open()
        out = ctypes.c_uint64()
        self._session._check(
            _lib.linkrs_result_rows_scanned(self._handle, ctypes.byref(out))
        )
        return out.value

    def rows(self):
        """All rows as a list of dicts via the JSON shortcut.

        The engine wraps the payload as a ``{"columns", "rows",
        "metadata"}`` envelope; the row list is returned. Cell values keep
        their tagged serde shape (``{"String": ...}``, ``{"BigInt": ...}``).
        """
        self._check_open()
        out = ctypes.c_void_p()
        self._session._check(_lib.linkrs_result_to_json(self._handle, ctypes.byref(out)))
        data = _take_json(out.value)
        if isinstance(data, dict) and isinstance(data.get("rows"), list):
            return data["rows"]
        return data

    def row(self, index):
        """One row as a dict via the JSON shortcut."""
        self._check_open()
        out = ctypes.c_void_p()
        self._session._check(
            _lib.linkrs_row_to_json(self._handle, index, ctypes.byref(out))
        )
        return _take_json(out.value)

    def _require_row(self, row):
        self._check_open()
        if row < 0 or row >= self.row_count():
            raise errors.NotFoundError(
                f"row index out of range: {row}", code=errors.LINKRS_NOTFOUND
            )

    def _require_column_name(self, row, col):
        self._require_row(row)
        name = str(col)
        if name not in self.column_names():
            raise errors.NotFoundError(
                f"unknown column: {col}", code=errors.LINKRS_NOTFOUND
            )
        return _encode_str(name)

    def _require_column_index(self, row, index):
        self._require_row(row)
        if index < 0 or index >= self.column_count():
            raise errors.NotFoundError(
                f"column index out of range: {index}",
                code=errors.LINKRS_NOTFOUND,
            )

    def cell_is_null(self, row, col):
        """Whether the cell at ``(row, column index)`` is an explicit NULL."""
        row = int(row)
        col = int(col)
        self._require_column_index(row, col)
        flag = _lib.linkrs_cell_is_null(self._handle, row, col)
        if flag < 0:
            raise errors.MisuseError(
                "cell index out of range", code=errors.LINKRS_MISUSE
            )
        return flag == 1

    def get_int(self, row, col):
        """Get an integer cell by column name."""
        c_col = self._require_column_name(int(row), col)
        out = ctypes.c_int64()
        self._session._check(
            _lib.linkrs_get_int(self._handle, int(row), c_col, ctypes.byref(out))
        )
        return int(out.value)

    def get_int_by_index(self, row, index):
        """Get an integer cell by column index."""
        index = int(index)
        self._require_column_index(int(row), index)
        out = ctypes.c_int64()
        self._session._check(
            _lib.linkrs_get_int_by_index(self._handle, int(row), index, ctypes.byref(out))
        )
        return int(out.value)

    def get_float(self, row, col):
        """Get a floating-point cell by column name."""
        c_col = self._require_column_name(int(row), col)
        out = ctypes.c_double()
        self._session._check(
            _lib.linkrs_get_float(self._handle, int(row), c_col, ctypes.byref(out))
        )
        return float(out.value)

    def get_float_by_index(self, row, index):
        """Get a floating-point cell by column index."""
        index = int(index)
        self._require_column_index(int(row), index)
        out = ctypes.c_double()
        self._session._check(
            _lib.linkrs_get_float_by_index(self._handle, int(row), index, ctypes.byref(out))
        )
        return float(out.value)

    def get_bool(self, row, col):
        """Get a boolean cell by column name."""
        c_col = self._require_column_name(int(row), col)
        out = ctypes.c_bool()
        self._session._check(
            _lib.linkrs_get_bool(self._handle, int(row), c_col, ctypes.byref(out))
        )
        return bool(out.value)

    def get_bool_by_index(self, row, index):
        """Get a boolean cell by column index."""
        index = int(index)
        self._require_column_index(int(row), index)
        out = ctypes.c_bool()
        self._session._check(
            _lib.linkrs_get_bool_by_index(self._handle, int(row), index, ctypes.byref(out))
        )
        return bool(out.value)

    def get_string(self, row, col):
        """Get a string cell by column name."""
        c_col = self._require_column_name(int(row), col)
        length = ctypes.c_int(-1)
        addr = _lib.linkrs_get_string(
            self._handle, int(row), c_col, ctypes.byref(length)
        )
        if not addr:
            raise errors.TypeMismatchError(
                "cell is not a string", code=errors.LINKRS_MISMATCH
            )
        return _take_string(addr)

    def get_string_by_index(self, row, index):
        """Get a string cell by column index."""
        index = int(index)
        self._require_column_index(int(row), index)
        length = ctypes.c_int(-1)
        addr = _lib.linkrs_get_string_by_index(
            self._handle, int(row), index, ctypes.byref(length)
        )
        if not addr:
            raise errors.TypeMismatchError(
                "cell is not a string", code=errors.LINKRS_MISMATCH
            )
        return _take_string(addr)

    def get_blob(self, row, col):
        """Get a binary cell by column name as a byte string copy."""
        c_col = self._require_column_name(int(row), col)
        length = ctypes.c_int(-1)
        ptr = _lib.linkrs_get_blob(self._handle, int(row), c_col, ctypes.byref(length))
        if length.value < 0 or not ptr:
            raise errors.TypeMismatchError(
                "cell is not a blob", code=errors.LINKRS_MISMATCH
            )
        return ctypes.string_at(ptr, length.value) if length.value else b""

    def get_blob_by_index(self, row, index):
        """Get a binary cell by column index as a byte string copy."""
        index = int(index)
        self._require_column_index(int(row), index)
        length = ctypes.c_int(-1)
        ptr = _lib.linkrs_get_blob_by_index(
            self._handle, int(row), index, ctypes.byref(length)
        )
        if length.value < 0 or not ptr:
            raise errors.TypeMismatchError(
                "cell is not a blob", code=errors.LINKRS_MISMATCH
            )
        return ctypes.string_at(ptr, length.value) if length.value else b""


class Transaction:
    """Owner of one linkrs_txn_t handle; keeps its session alive."""

    def __init__(self, handle, session, readonly=False):
        self._handle = handle
        self._session = session
        self._readonly = readonly
        self._completed = False

    @property
    def closed(self):
        return self._handle is None

    def close(self):
        if self._handle is not None:
            _lib.linkrs_txn_free(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, exc_type, _exc, _tb):
        try:
            if not self._completed:
                if exc_type is None and not self._readonly:
                    self.commit()
                else:
                    self.rollback()
        finally:
            self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("transaction is closed", code=errors.LINKRS_MISUSE)

    def execute(self, query):
        self._check_open()
        out = ctypes.c_void_p()
        self._session._check(
            _lib.linkrs_txn_execute(self._handle, _encode_str(query), ctypes.byref(out))
        )
        return Result(out.value, self._session)

    def execute_params(self, query, params):
        self._check_open()
        params = list(params)
        values, keepalive = _pack_values(params)
        out = ctypes.c_void_p()
        if params:
            self._session._check(
                _lib.linkrs_txn_execute_params(
                    self._handle, _encode_str(query), values, len(params),
                    ctypes.byref(out),
                )
            )
        else:
            self._session._check(
                _lib.linkrs_txn_execute(self._handle, _encode_str(query), ctypes.byref(out))
            )
        keepalive.clear()
        return Result(out.value, self._session)

    def execute_named_params(self, query, params):
        """Execute with ``@name`` bindings resolved from a mapping."""
        self._check_open()
        params = dict(params)
        if not params:
            return self.execute(query)
        names, values, keepalive = _pack_named(params)
        out = ctypes.c_void_p()
        self._session._check(
            _lib.linkrs_txn_execute_named_params(
                self._handle, _encode_str(query), names, values, len(params),
                ctypes.byref(out),
            )
        )
        keepalive.clear()
        return Result(out.value, self._session)

    def execute_with_variables(self, query, params=None, variables=None):
        """Execute with ``@name`` parameters and ``$name`` variable bindings."""
        self._check_open()
        params = dict(params or {})
        variables = dict(variables or {})
        if not params and not variables:
            return self.execute(query)
        if params:
            p_names, p_values, p_keep = _pack_named(params)
        else:
            p_names, p_values, p_keep = None, None, []
        if variables:
            v_names, v_values, v_keep = _pack_named(variables)
        else:
            v_names, v_values, v_keep = None, None, []
        out = ctypes.c_void_p()
        self._session._check(
            _lib.linkrs_txn_execute_with_variables(
                self._handle, _encode_str(query),
                p_names, p_values, len(params),
                v_names, v_values, len(variables),
                ctypes.byref(out),
            )
        )
        p_keep.clear()
        v_keep.clear()
        return Result(out.value, self._session)

    def commit(self):
        self._check_open()
        self._session._check(_lib.linkrs_txn_commit(self._handle))
        self._completed = True

    def rollback(self):
        self._check_open()
        self._session._check(_lib.linkrs_txn_rollback(self._handle))
        self._completed = True

    def savepoint(self, name):
        self._check_open()
        save_id = _lib.linkrs_txn_savepoint(self._handle, _encode_str(name))
        if save_id < 0:
            # No status code travels with the id; the detail is thread-local.
            raise errors.LinkrsError(_last_message())
        return save_id

    def release_savepoint(self, save_id):
        self._check_open()
        self._session._check(_lib.linkrs_txn_release_savepoint(self._handle, save_id))

    def rollback_to_savepoint(self, save_id):
        self._check_open()
        self._session._check(_lib.linkrs_txn_rollback_to_savepoint(self._handle, save_id))

    def info(self):
        """Transaction description as a parsed JSON object."""
        self._check_open()
        out = ctypes.c_void_p()
        self._session._check(_lib.linkrs_txn_info(self._handle, ctypes.byref(out)))
        return _take_json(out.value)

    def list_savepoints(self):
        """Active savepoints as a parsed JSON list."""
        self._check_open()
        out = ctypes.c_void_p()
        self._session._check(
            _lib.linkrs_txn_list_savepoints(self._handle, ctypes.byref(out))
        )
        return _take_json(out.value)

    def find_savepoint(self, name):
        """Savepoint id for name, or -1 when absent."""
        self._check_open()
        return _lib.linkrs_txn_find_savepoint(self._handle, _encode_str(name))


class Batch:
    """Owner of one linkrs_batch_t handle; keeps its session alive."""

    def __init__(self, handle, session):
        self._handle = handle
        self._session = session

    @property
    def closed(self):
        return self._handle is None

    def close(self):
        if self._handle is not None:
            _lib.linkrs_batch_free(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("batch is closed", code=errors.LINKRS_MISUSE)
        return self._handle

    def add_vertex(self, vid, tag):
        """Buffer one vertex id under a single tag."""
        handle = self._check_open()
        values, keepalive = _pack_values([vid])
        self._session._check(
            _lib.linkrs_batch_add_vertex(handle, values, _encode_str(str(tag)))
        )
        keepalive.clear()

    def add_vertices(self, vids, tag):
        """Buffer many vertex ids under one tag, in order."""
        handle = self._check_open()
        items = list(vids)
        if not items:
            self._session._check(
                _lib.linkrs_batch_add_vertices(
                    handle, None, 0, _encode_str(str(tag))
                )
            )
            return
        values, keepalive = _pack_values(items)
        self._session._check(
            _lib.linkrs_batch_add_vertices(
                handle, values, len(items), _encode_str(str(tag))
            )
        )
        keepalive.clear()

    def add_edge(self, src_vid, dst_vid, edge_type):
        """Buffer one edge between two vertex ids."""
        handle = self._check_open()
        src_values, src_keep = _pack_values([src_vid])
        dst_values, dst_keep = _pack_values([dst_vid])
        self._session._check(
            _lib.linkrs_batch_add_edge(
                handle, src_values, dst_values, _encode_str(str(edge_type))
            )
        )
        src_keep.clear()
        dst_keep.clear()

    def add_edges(self, edges, edge_type):
        """Buffer edges from an iterable of ``(src_vid, dst_vid)`` pairs."""
        handle = self._check_open()
        pairs = list(edges)
        sources = [pair[0] for pair in pairs]
        targets = [pair[1] for pair in pairs]
        src_values, src_keep = _pack_values(sources)
        dst_values, dst_keep = _pack_values(targets)
        self._session._check(
            _lib.linkrs_batch_add_edges(
                handle,
                src_values if sources else None,
                dst_values if targets else None,
                len(pairs),
                _encode_str(str(edge_type)),
            )
        )
        src_keep.clear()
        dst_keep.clear()

    def execute(self):
        """Flush all buffered vertices and edges."""
        handle = self._check_open()
        self._session._check(_lib.linkrs_batch_execute(handle))

    def vertices_inserted(self):
        handle = self._check_open()
        count = ctypes.c_int()
        self._session._check(
            _lib.linkrs_batch_vertices_inserted(handle, ctypes.byref(count))
        )
        return count.value

    def edges_inserted(self):
        handle = self._check_open()
        count = ctypes.c_int()
        self._session._check(
            _lib.linkrs_batch_edges_inserted(handle, ctypes.byref(count))
        )
        return count.value

    def buffered_vertices(self):
        handle = self._check_open()
        count = _lib.linkrs_batch_buffered_vertices(handle)
        if count < 0:
            raise errors.LinkrsError(_last_message())
        return count

    def buffered_edges(self):
        handle = self._check_open()
        count = _lib.linkrs_batch_buffered_edges(handle)
        if count < 0:
            raise errors.LinkrsError(_last_message())
        return count

    def result(self):
        """Batch counters and recorded errors as a parsed JSON object."""
        handle = self._check_open()
        out = ctypes.c_void_p()
        self._session._check(
            _lib.linkrs_batch_result_json(handle, ctypes.byref(out))
        )
        return _take_json(out.value)


class Statement:
    """Owner of one linkrs_stmt_t handle; keeps its session alive."""

    def __init__(self, handle, session):
        self._handle = handle
        self._session = session

    @property
    def closed(self):
        return self._handle is None

    def close(self):
        if self._handle is not None:
            _lib.linkrs_stmt_free(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("statement is closed", code=errors.LINKRS_MISUSE)
        return self._handle

    def bind(self, name, value):
        """Bind one ``@name`` parameter; rebinding replaces the old value."""
        handle = self._check_open()
        values, keepalive = _pack_values([value])
        self._session._check(
            _lib.linkrs_stmt_bind(handle, _encode_str(str(name)), values)
        )
        keepalive.clear()

    def bind_many(self, params):
        """Merge a mapping of ``@name`` bindings into the statement."""
        handle = self._check_open()
        params = dict(params)
        if not params:
            return
        names, values, keepalive = _pack_named(params)
        self._session._check(
            _lib.linkrs_stmt_bind_many(handle, names, values, len(params))
        )
        keepalive.clear()

    def clear_bindings(self):
        handle = self._check_open()
        self._session._check(_lib.linkrs_stmt_clear_bindings(handle))

    def reset(self):
        handle = self._check_open()
        self._session._check(_lib.linkrs_stmt_reset(handle))

    def execute(self):
        """Execute with the current bindings and return a result set."""
        handle = self._check_open()
        out = ctypes.c_void_p()
        self._session._check(_lib.linkrs_stmt_execute(handle, ctypes.byref(out)))
        return Result(out.value, self._session)

    def execute_update(self):
        """Execute and return the number of rows returned."""
        handle = self._check_open()
        out = ctypes.c_uint64()
        self._session._check(
            _lib.linkrs_stmt_execute_update(handle, ctypes.byref(out))
        )
        return out.value

    def param_count(self):
        handle = self._check_open()
        out = ctypes.c_int()
        self._session._check(
            _lib.linkrs_stmt_param_count(handle, ctypes.byref(out))
        )
        return out.value

    def param_name(self, index):
        """Parameter name at a zero-based index, or None when out of range."""
        handle = self._check_open()
        addr = _lib.linkrs_stmt_param_name(handle, int(index))
        if not addr:
            return None
        return _take_string(addr)

    def param_names(self):
        return [self.param_name(i) for i in range(self.param_count())]

    def execute_repeated(self, batches):
        """Execute once per parameter object; returns total rows returned."""
        handle = self._check_open()
        out = ctypes.c_uint64()
        self._session._check(
            _lib.linkrs_stmt_execute_repeated(
                handle, _encode_json_text(batches), ctypes.byref(out)
            )
        )
        return out.value

    def query(self):
        """SQL text the statement was prepared from."""
        handle = self._check_open()
        addr = _lib.linkrs_stmt_query(handle)
        if not addr:
            raise errors.LinkrsError(_last_message())
        return _take_string(addr)


class BusyHandler:
    """Caller-driven busy retry accounting; the engine never calls it."""

    def __init__(self, timeout_ms):
        handle = _lib.linkrs_busy_handler_create(int(timeout_ms))
        if not handle:
            raise errors.LinkrsError(
                "failed to allocate busy handler", code=errors.LINKRS_NOMEM
            )
        self._handle = handle

    @property
    def closed(self):
        return self._handle is None

    def _require_open(self):
        if self._handle is None:
            raise errors.MisuseError(
                "busy handler is closed", code=errors.LINKRS_MISUSE
            )
        return self._handle

    def close(self):
        """Release the busy handler; safe to call more than once."""
        if self._handle is not None:
            _lib.linkrs_busy_handler_free(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def handle(self):
        """Record one busy wait step; True means keep waiting."""
        return bool(_lib.linkrs_busy_handler_handle(self._require_open()))

    def is_timeout(self):
        """Whether the busy timeout has expired."""
        return bool(_lib.linkrs_busy_handler_is_timeout(self._require_open()))

    def retry_count(self):
        """Number of retry steps recorded so far."""
        return int(_lib.linkrs_busy_handler_retry_count(self._require_open()))

    def elapsed_ms(self):
        """Elapsed milliseconds since creation or the last reset."""
        return int(_lib.linkrs_busy_handler_elapsed_ms(self._require_open()))

    def reset(self):
        """Reset retry count and elapsed timer."""
        self._handle_check(
            _lib.linkrs_busy_handler_reset(self._require_open())
        )

    def _handle_check(self, code):
        if code != errors.LINKRS_OK:
            raise errors.MisuseError(
                _last_message() or "busy handler is closed",
                code=code,
            )


def _decode_c_value(value):
    """Convert a ``linkrs_value_t`` copy into a Python scalar."""
    kind = int(value.type_)
    if kind == _VALUE_NULL:
        return None
    if kind == _VALUE_BOOL:
        return bool(value.data.boolean)
    if kind == _VALUE_INT:
        return int(value.data.integer)
    if kind == _VALUE_FLOAT:
        return float(value.data.floating)
    if kind == _VALUE_STRING:
        raw = value.data.string
        if not raw.data or raw.len == 0:
            return ""
        return ctypes.string_at(raw.data, raw.len).decode("utf-8", "replace")
    if kind == _VALUE_BLOB:
        raw = value.data.blob
        if not raw.data or raw.len == 0:
            return b""
        return ctypes.string_at(raw.data, raw.len)
    raise errors.MisuseError(
        f"unsupported callback value type: {kind}", code=errors.LINKRS_MISUSE
    )


class FunctionContext:
    """Execution context passed to Python UDF callbacks.

    Only valid during the callback invocation. Arguments are copied out of the
    native buffer on demand; ``set_result(result)`` or the callback return value
    supplies the function result.
    """

    def __init__(self, handle):
        self._handle = handle
        self._result_set = False
        self._error_set = False

    def arg_count(self):
        return int(_lib.linkrs_context_arg_count(self._handle))

    def result_type(self):
        return int(_lib.linkrs_context_result_type(self._handle))

    def user_data(self):
        return int(_lib.linkrs_context_user_data(self._handle) or 0)

    def arg(self, index):
        ptr = _lib.linkrs_context_get_arg(self._handle, int(index))
        if not ptr:
            return None
        return _decode_c_value(ptr.contents)

    def args(self):
        return [self.arg(index) for index in range(self.arg_count())]

    def set_result(self, value):
        values, _keepalive = _pack_values([value])
        code = _lib.linkrs_context_set_result(self._handle, values)
        if code != errors.LINKRS_OK:
            raise errors.MisuseError(
                _last_message() or "failed to set function result", code=code
            )
        self._result_set = True

    def set_error(self, message):
        code = _lib.linkrs_context_set_error(
            self._handle, _encode_str(str(message))
        )
        if code != errors.LINKRS_OK:
            raise errors.MisuseError(
                _last_message() or "failed to set function error", code=code
            )
        self._error_set = True


class Session:
    """Owner of one linkrs_session_t handle; keeps its database alive."""

    def __init__(self, handle, database):
        self._handle = handle
        self._database = database
        self._callbacks = {}
        self._hook_callbacks = {}
        self._next_token = 1

    @property
    def closed(self):
        return self._handle is None

    def close(self):
        if self._handle is not None:
            _lib.linkrs_session_close(self._handle)
            self._handle = None
        self._callbacks.clear()
        self._hook_callbacks.clear()

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("session is closed", code=errors.LINKRS_MISUSE)

    def _check(self, code):
        if code == errors.LINKRS_OK:
            return
        extended = _lib.linkrs_extended_errcode(self._handle) if self._handle else 0
        offset = None
        if self._handle:
            raw_offset = _lib.linkrs_error_offset(self._handle)
            offset = raw_offset if raw_offset >= 0 else None
        errors.raise_for_code(code, _last_message(), extended=extended, offset=offset)

    def use_space(self, name):
        self._check_open()
        self._check(_lib.linkrs_session_use_space(self._handle, _encode_str(name)))

    def current_space(self):
        self._check_open()
        addr = _lib.linkrs_session_current_space(self._handle)
        if not addr:
            return None
        return _take_string(addr)

    def execute(self, query):
        self._check_open()
        out = ctypes.c_void_p()
        self._check(_lib.linkrs_execute(self._handle, _encode_str(query), ctypes.byref(out)))
        return Result(out.value, self)

    def execute_params(self, query, params):
        self._check_open()
        params = list(params)
        values, keepalive = _pack_values(params)
        out = ctypes.c_void_p()
        if params:
            self._check(
                _lib.linkrs_execute_params(
                    self._handle, _encode_str(query), values, len(params),
                    ctypes.byref(out),
                )
            )
        else:
            self._check(
                _lib.linkrs_execute(self._handle, _encode_str(query), ctypes.byref(out))
            )
        keepalive.clear()
        return Result(out.value, self)

    def validate_query(self, query):
        """Return True when the query parses; otherwise raise."""
        self._check_open()
        self._check(_lib.linkrs_validate_query(self._handle, _encode_str(query)))
        return True

    def explain_query(self, query):
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_explain_query(self._handle, _encode_str(query), ctypes.byref(out))
        )
        return Result(out.value, self)

    def statistics(self):
        self._check_open()
        stats = _native.LinkrsSessionStatistics()
        self._check(_lib.linkrs_session_get_statistics(self._handle, ctypes.byref(stats)))
        return {
            "last_changes": stats.last_changes,
            "total_changes": stats.total_changes,
            "last_insert_vertex_id": stats.last_insert_vertex_id,
            "last_insert_edge_id": stats.last_insert_edge_id,
        }

    def begin(self):
        self._check_open()
        out = ctypes.c_void_p()
        self._check(_lib.linkrs_txn_begin(self._handle, ctypes.byref(out)))
        return Transaction(out.value, self)

    def begin_readonly(self):
        self._check_open()
        out = ctypes.c_void_p()
        self._check(_lib.linkrs_txn_begin_readonly(self._handle, ctypes.byref(out)))
        return Transaction(out.value, self, readonly=True)

    def begin_with_config(self, config=None):
        """Begin a transaction from a JSON config object or string."""
        self._check_open()
        text = None
        readonly = False
        if isinstance(config, str):
            text = config
            try:
                parsed = json.loads(config)
            except ValueError:
                parsed = None
            if isinstance(parsed, dict):
                readonly = bool(parsed.get("read_only"))
        elif config is not None:
            if not hasattr(config, "items"):
                raise errors.MisuseError(
                    "config must be a mapping, JSON string or None",
                    code=errors.LINKRS_MISUSE,
                )
            readonly = bool(config.get("read_only"))
            text = json.dumps(config)
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_txn_begin_with_config(self._handle, _encode_str(text), ctypes.byref(out))
        )
        return Transaction(out.value, self, readonly=readonly)

    def set_autocommit(self, enabled):
        self._check_open()
        self._check(_lib.linkrs_session_set_autocommit(self._handle, bool(enabled)))

    def get_autocommit(self):
        self._check_open()
        return bool(_lib.linkrs_session_get_autocommit(self._handle))

    def busy_timeout(self, timeout_ms):
        self._check_open()
        self._check(_lib.linkrs_busy_timeout(self._handle, int(timeout_ms)))

    def busy_timeout_get(self):
        self._check_open()
        value = _lib.linkrs_busy_timeout_get(self._handle)
        if value < 0:
            raise errors.LinkrsError(_last_message())
        return value

    def interrupt(self):
        self._check_open()
        self._check(_lib.linkrs_connection_interrupt(self._handle))

    def clear_interrupt(self):
        self._check_open()
        self._check(_lib.linkrs_connection_clear_interrupt(self._handle))

    def is_interrupted(self):
        self._check_open()
        flag = _lib.linkrs_connection_is_interrupted(self._handle)
        if flag < 0:
            raise errors.LinkrsError(_last_message())
        return bool(flag)

    def changes(self):
        self._check_open()
        return _lib.linkrs_session_changes(self._handle)

    def total_changes(self):
        self._check_open()
        return _lib.linkrs_session_total_changes(self._handle)

    def last_insert_vertex_id(self):
        self._check_open()
        out = ctypes.c_uint64()
        self._check(
            _lib.linkrs_session_last_insert_vertex_id(self._handle, ctypes.byref(out))
        )
        return out.value

    def last_insert_edge_id(self):
        self._check_open()
        out = ctypes.c_uint64()
        self._check(
            _lib.linkrs_session_last_insert_edge_id(self._handle, ctypes.byref(out))
        )
        return out.value

    def execute_named_params(self, query, params):
        """Execute with ``@name`` bindings resolved from a mapping."""
        self._check_open()
        params = dict(params)
        if not params:
            return self.execute(query)
        names, values, keepalive = _pack_named(params)
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_execute_named_params(
                self._handle, _encode_str(query), names, values, len(params),
                ctypes.byref(out),
            )
        )
        keepalive.clear()
        return Result(out.value, self)

    def execute_with_variables(self, query, params=None, variables=None):
        """Execute with ``@name`` parameters and ``$name`` variable bindings."""
        self._check_open()
        params = dict(params or {})
        variables = dict(variables or {})
        if not params and not variables:
            return self.execute(query)
        if params:
            p_names, p_values, p_keep = _pack_named(params)
        else:
            p_names, p_values, p_keep = None, None, []
        if variables:
            v_names, v_values, v_keep = _pack_named(variables)
        else:
            v_names, v_values, v_keep = None, None, []
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_execute_with_variables(
                self._handle, _encode_str(query),
                p_names, p_values, len(params),
                v_names, v_values, len(variables),
                ctypes.byref(out),
            )
        )
        p_keep.clear()
        v_keep.clear()
        return Result(out.value, self)

    def batch(self, batch_size=100):
        """Create a batch inserter bound to this session."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_batch_inserter_create(
                self._handle, int(batch_size), ctypes.byref(out)
            )
        )
        return Batch(out.value, self)

    def prepare(self, query):
        """Prepare a statement whose ``@name`` parameters can be bound."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(_lib.linkrs_prepare(self._handle, _encode_str(query), ctypes.byref(out)))
        return Statement(out.value, self)

    def load_extension(self, path):
        """Load a dynamic UDF extension library."""
        self._check_open()
        self._check(
            _lib.linkrs_load_extension(self._handle, _encode_str(str(path)))
        )

    def unload_extension(self, name):
        """Unload a previously loaded dynamic UDF extension."""
        self._check_open()
        self._check(
            _lib.linkrs_unload_extension(self._handle, _encode_str(str(name)))
        )

    def reload_extension(self, name):
        """Reload a loaded extension; returns whether it was actually reloaded."""
        self._check_open()
        reloaded = ctypes.c_int(0)
        self._check(
            _lib.linkrs_reload_extension(
                self._handle, _encode_str(str(name)), ctypes.byref(reloaded)
            )
        )
        return bool(reloaded.value)

    def list_extensions(self):
        """List loaded extensions as parsed JSON entries."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(_lib.linkrs_list_extensions(self._handle, ctypes.byref(out)))
        if not out.value:
            return []
        return _take_json(out.value)

    def install_extension(self, source):
        """Install an extension from a source string; returns its name."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_install_extension(
                self._handle, _encode_str(str(source)), ctypes.byref(out)
            )
        )
        if not out.value:
            return None
        return _take_string(out.value)

    def set_variable(self, name, value):
        """Assign a ``$name`` session variable (transaction-aware)."""
        self._check_open()
        values, keepalive = _pack_values([value])
        self._check(
            _lib.linkrs_session_set_variable(
                self._handle, _encode_str(str(name)), values
            )
        )
        keepalive.clear()

    def get_variable(self, name):
        """Read one session variable in engine serde encoding, or raise."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_session_get_variable(
                self._handle, _encode_str(str(name)), ctypes.byref(out)
            )
        )
        return _take_json(out.value)

    def remove_variable(self, name):
        """Remove a session variable; raises not-found when absent."""
        self._check_open()
        self._check(
            _lib.linkrs_session_remove_variable(self._handle, _encode_str(str(name)))
        )

    def variables(self):
        """All session variables as a parsed JSON object."""
        self._check_open()
        addr = _lib.linkrs_session_variables_snapshot(self._handle)
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def fulltext_search(self, tag, field, query, limit=10):
        """Fulltext search over ``(tag, field)`` as a parsed hit list."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_fulltext_search(
                self._handle, _encode_str(str(tag)), _encode_str(str(field)),
                _encode_str(str(query)), int(limit), ctypes.byref(out),
            )
        )
        return _take_json(out.value)

    def hybrid_search(
        self,
        tag,
        field,
        strategy="rrf",
        alpha=0.5,
        rrf_k=0,
        per_branch_limit=10,
        fused_limit=10,
        yield_fields=None,
        query_text="",
        vector=None,
    ):
        """Fused fulltext + vector search over ``(tag, field)``."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_hybrid_search(
                self._handle, _encode_str(str(tag)), _encode_str(str(field)),
                _encode_str(str(strategy)), float(alpha), int(rrf_k),
                int(per_branch_limit), int(fused_limit),
                _encode_json_arg(yield_fields, []),
                _encode_str(str(query_text)),
                _encode_json_arg(vector, []),
                ctypes.byref(out),
            )
        )
        return _take_json(out.value)

    def vector_create_index(self, tag, field, vector_size, distance="cosine"):
        """Create a vector index over ``(tag, field)``; returns its collection."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_vector_create_index(
                self._handle, _encode_str(str(tag)), _encode_str(str(field)),
                int(vector_size), _encode_str(str(distance)), ctypes.byref(out),
            )
        )
        if not out.value:
            return None
        return _take_string(out.value)

    def vector_drop_index(self, tag, field):
        """Drop the vector index over ``(tag, field)``."""
        self._check_open()
        self._check(
            _lib.linkrs_vector_drop_index(
                self._handle, _encode_str(str(tag)), _encode_str(str(field))
            )
        )

    def vector_search(self, tag, field, vector, limit=10, threshold=-1.0):
        """Vector search over ``(tag, field)`` as a parsed hit list."""
        self._check_open()
        out = ctypes.c_void_p()
        self._check(
            _lib.linkrs_vector_search(
                self._handle, _encode_str(str(tag)), _encode_str(str(field)),
                _encode_json_arg(vector, []), int(limit), float(threshold),
                ctypes.byref(out),
            )
        )
        return _take_json(out.value)

    def _new_callback_token(self):
        token = self._next_token
        self._next_token += 1
        return token

    def _make_destroy_thunk(self):
        def thunk(user_data):
            token = int(user_data or 0)
            entry = self._callbacks.pop(token, None)
            if entry is None:
                return
            destroy = entry.get("destroy")
            if destroy is not None:
                try:
                    destroy()
                except Exception:
                    pass

        return _native._function_destroy_callback_t(thunk)

    def _make_scalar_callback(self, token, function):
        def thunk(ctx, _argc, _argv):
            context = FunctionContext(ctx)
            try:
                args = context.args()
                result = function(context, args)
                if not context._result_set and not context._error_set:
                    context.set_result(result)
            except BaseException as exc:
                try:
                    context.set_error(f"{type(exc).__name__}: {exc}")
                except Exception:
                    pass

        return _native._scalar_callback_t(thunk)

    def _make_aggregate_step_callback(self, token, function):
        def thunk(ctx, _argc, _argv):
            context = FunctionContext(ctx)
            try:
                args = context.args()
                function(context, args)
            except BaseException as exc:
                try:
                    context.set_error(f"{type(exc).__name__}: {exc}")
                except Exception:
                    pass

        return _native._aggregate_step_callback_t(thunk)

    def _make_aggregate_final_callback(self, function):
        def thunk(ctx):
            context = FunctionContext(ctx)
            try:
                result = function(context)
                if not context._result_set and not context._error_set:
                    context.set_result(result)
            except BaseException as exc:
                try:
                    context.set_error(f"{type(exc).__name__}: {exc}")
                except Exception:
                    pass

        return _native._aggregate_final_callback_t(thunk)

    def create_function(self, name, argc, callback, destroy=None):
        """Register a scalar UDF; ``callback(context, args)`` returns a value."""
        self._check_open()
        if not callable(callback):
            raise errors.MisuseError(
                "callback must be callable", code=errors.LINKRS_MISUSE
            )
        if destroy is not None and not callable(destroy):
            raise errors.MisuseError(
                "destroy must be callable", code=errors.LINKRS_MISUSE
            )
        token = self._new_callback_token()
        scalar_cb = self._make_scalar_callback(token, callback)
        destroy_cb = self._make_destroy_thunk()
        self._callbacks[token] = {
            "scalar": scalar_cb,
            "destroy_cb": destroy_cb,
            "destroy": destroy,
        }
        code = _lib.linkrs_create_function(
            self._handle, _encode_str(str(name)), int(argc),
            ctypes.c_void_p(token), scalar_cb, destroy_cb,
        )
        if code != errors.LINKRS_OK:
            self._callbacks.pop(token, None)
            self._check(code)

    def create_aggregate(self, name, argc, step, final, destroy=None):
        """Register an aggregate UDF; step/final run in the aggregation engine."""
        self._check_open()
        if not callable(step) or not callable(final):
            raise errors.MisuseError(
                "step and final must be callable", code=errors.LINKRS_MISUSE
            )
        if destroy is not None and not callable(destroy):
            raise errors.MisuseError(
                "destroy must be callable", code=errors.LINKRS_MISUSE
            )
        token = self._new_callback_token()
        step_cb = self._make_aggregate_step_callback(token, step)
        final_cb = self._make_aggregate_final_callback(final)
        destroy_cb = self._make_destroy_thunk()
        self._callbacks[token] = {
            "step": step_cb,
            "final": final_cb,
            "destroy_cb": destroy_cb,
            "destroy": destroy,
        }
        code = _lib.linkrs_create_aggregate(
            self._handle, _encode_str(str(name)), int(argc),
            ctypes.c_void_p(token), step_cb, final_cb, destroy_cb,
        )
        if code != errors.LINKRS_OK:
            self._callbacks.pop(token, None)
            self._check(code)

    def delete_function(self, name):
        """Unregister a UDF; runs its destroy callback when present."""
        self._check_open()
        self._check(_lib.linkrs_delete_function(self._handle, _encode_str(str(name))))

    def set_trace(self, callback):
        """Install or clear (``None``) the SQL trace callback."""
        self._check_open()
        if callback is None:
            cb = _native._trace_callback_t()
        else:
            def thunk(sql, _user_data, _fn=callback):
                try:
                    _fn(
                        sql.decode("utf-8", "replace")
                        if isinstance(sql, (bytes, bytearray))
                        else (sql or "")
                    )
                except Exception:
                    pass

            cb = _native._trace_callback_t(thunk)
        code = _lib.linkrs_trace(self._handle, cb, None)
        if code != errors.LINKRS_OK:
            self._check(code)
        if callback is None:
            self._hook_callbacks.pop("trace", None)
        else:
            self._hook_callbacks["trace"] = cb

    def set_commit_hook(self, callback):
        """Install or clear (``None``) the commit hook.

        The callback returns a truthy value to veto the commit.
        """
        self._check_open()
        if callback is None:
            cb = _native._commit_hook_callback_t()
        else:
            def thunk(_user_data, _fn=callback):
                try:
                    return 1 if _fn() else 0
                except Exception:
                    return 1

            cb = _native._commit_hook_callback_t(thunk)
        _lib.linkrs_commit_hook(self._handle, cb, None)
        if callback is None:
            self._hook_callbacks.pop("commit", None)
        else:
            self._hook_callbacks["commit"] = cb

    def set_rollback_hook(self, callback):
        """Install or clear (``None``) the rollback hook."""
        self._check_open()
        if callback is None:
            cb = _native._rollback_hook_callback_t()
        else:
            def thunk(_user_data, _fn=callback):
                try:
                    _fn()
                except Exception:
                    pass

            cb = _native._rollback_hook_callback_t(thunk)
        _lib.linkrs_rollback_hook(self._handle, cb, None)
        if callback is None:
            self._hook_callbacks.pop("rollback", None)
        else:
            self._hook_callbacks["rollback"] = cb

    def set_update_hook(self, callback):
        """Install or clear (``None``) the update hook.

        The callback receives ``(operation, database, table, rowid)``.
        """
        self._check_open()
        if callback is None:
            cb = _native._update_hook_callback_t()
        else:
            def thunk(_user_data, operation, database, table, rowid, _fn=callback):
                try:
                    _fn(
                        int(operation),
                        database.decode("utf-8", "replace") if database else None,
                        table.decode("utf-8", "replace") if table else None,
                        int(rowid),
                    )
                except Exception:
                    pass

            cb = _native._update_hook_callback_t(thunk)
        _lib.linkrs_update_hook(self._handle, cb, None)
        if callback is None:
            self._hook_callbacks.pop("update", None)
        else:
            self._hook_callbacks["update"] = cb

    def export_result_to_file(self, result, path, format=0):
        """Write an executed result to CSV (0) or JSONL (1); returns row count."""
        self._check_open()
        result._check_open()
        out = ctypes.c_uint64()
        self._check(
            _lib.linkrs_export_result_to_file(
                self._handle, result._handle, _encode_str(str(path)), int(format),
                ctypes.byref(out),
            )
        )
        return out.value


class Database:
    """Owner of one linkrs_t database handle."""

    def __init__(self, handle):
        self._handle = handle

    @property
    def closed(self):
        return self._handle is None

    @classmethod
    def open(cls, path):
        handle = ctypes.c_void_p()
        code = _lib.linkrs_open(_encode_str(str(path)), ctypes.byref(handle))
        if code != errors.LINKRS_OK:
            errors.raise_for_code(code, _last_message())
        return cls(handle.value)

    @classmethod
    def open_memory(cls):
        handle = ctypes.c_void_p()
        code = _lib.linkrs_open_memory(ctypes.byref(handle))
        if code != errors.LINKRS_OK:
            errors.raise_for_code(code, _last_message())
        return cls(handle.value)

    @classmethod
    def open_with_config(cls, config):
        if config._handle is None:
            raise errors.MisuseError("config is closed", code=errors.LINKRS_MISUSE)
        handle = ctypes.c_void_p()
        code = _lib.linkrs_open_with_config(config._handle, ctypes.byref(handle))
        if code != errors.LINKRS_OK:
            errors.raise_for_code(code, _last_message())
        return cls(handle.value)

    def close(self):
        if self._handle is not None:
            _lib.linkrs_close(self._handle)
            self._handle = None

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.close()

    def __del__(self):
        try:
            self.close()
        except Exception:
            pass

    def _check_open(self):
        if self._handle is None:
            raise errors.MisuseError("database is closed", code=errors.LINKRS_MISUSE)

    def _check(self, code):
        errors.raise_for_code(code, _last_message())

    @property
    def errcode(self):
        if self._handle is None:
            return errors.LINKRS_MISUSE
        return _lib.linkrs_errcode(self._handle)

    @property
    def last_message(self):
        return _last_message()

    @staticmethod
    def libversion():
        return _lib.linkrs_libversion().decode("utf-8")

    def session(self):
        self._check_open()
        out = ctypes.c_void_p()
        self._check(_lib.linkrs_session_create(self._handle, ctypes.byref(out)))
        return Session(out.value, self)

    def create_space(self, name, partitions=1, replicas=1, vid_type=None, comment=None):
        self._check_open()
        self._check(
            _lib.linkrs_create_space(
                self._handle, _encode_str(name), partitions, replicas,
                _encode_str(vid_type), _encode_str(comment),
            )
        )

    def drop_space(self, name):
        self._check_open()
        self._check(_lib.linkrs_drop_space(self._handle, _encode_str(name)))

    def list_spaces(self):
        self._check_open()
        addr = _lib.linkrs_list_spaces(self._handle)
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def get_space(self, name):
        self._check_open()
        addr = _lib.linkrs_get_space(self._handle, _encode_str(name))
        if not addr:
            return None
        return _take_json(addr)

    def create_tag(self, space, name, properties=None):
        self._check_open()
        self._check(
            _lib.linkrs_create_tag(
                self._handle, _encode_str(space), _encode_str(name),
                _encode_json(properties),
            )
        )

    def drop_tag(self, space, name):
        self._check_open()
        self._check(
            _lib.linkrs_drop_tag(self._handle, _encode_str(space), _encode_str(name))
        )

    def list_tags(self, space):
        self._check_open()
        addr = _lib.linkrs_list_tags(self._handle, _encode_str(space))
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def get_tag(self, space, name):
        self._check_open()
        addr = _lib.linkrs_get_tag(
            self._handle, _encode_str(space), _encode_str(name)
        )
        if not addr:
            return None
        return _take_json(addr)

    def create_edge_type(self, space, name, properties=None):
        self._check_open()
        self._check(
            _lib.linkrs_create_edge_type(
                self._handle, _encode_str(space), _encode_str(name),
                _encode_json(properties),
            )
        )

    def drop_edge_type(self, space, name):
        self._check_open()
        self._check(
            _lib.linkrs_drop_edge_type(
                self._handle, _encode_str(space), _encode_str(name)
            )
        )

    def list_edge_types(self, space):
        self._check_open()
        addr = _lib.linkrs_list_edge_types(self._handle, _encode_str(space))
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def get_edge_type(self, space, name):
        self._check_open()
        addr = _lib.linkrs_get_edge_type(
            self._handle, _encode_str(space), _encode_str(name)
        )
        if not addr:
            return None
        return _take_json(addr)

    def get_config_value(self, section, key):
        """Runtime ``section.key`` configuration value, or None when unknown."""
        self._check_open()
        addr = _lib.linkrs_config_get_value(
            self._handle, _encode_str(section), _encode_str(key)
        )
        if not addr:
            return None
        return _take_string(addr)

    def update_config_value(self, section, key, value):
        self._check_open()
        self._check(
            _lib.linkrs_config_update_value(
                self._handle, _encode_str(section), _encode_str(key),
                _encode_str(str(value)),
            )
        )

    def reset_config_value(self, section, key):
        self._check_open()
        self._check(
            _lib.linkrs_config_reset_value(
                self._handle, _encode_str(section), _encode_str(key)
            )
        )

    def bulk_update_config(self, updates):
        """Apply a mapping or JSON object of ``"section.key" -> value``."""
        self._check_open()
        self._check(
            _lib.linkrs_config_bulk_update(self._handle, _encode_json_text(updates))
        )

    def overview(self):
        """Database overview as a parsed JSON object."""
        self._check_open()
        addr = _lib.linkrs_database_overview(self._handle)
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def export_to_file(self, query, path, format=0):
        """Run a query and write CSV (0) or JSONL (1); returns row count."""
        self._check_open()
        out = ctypes.c_uint64()
        self._check(
            _lib.linkrs_export_to_file(
                self._handle, _encode_str(query), _encode_str(str(path)), int(format),
                ctypes.byref(out),
            )
        )
        return out.value

    def kill_transaction(self, txn_id):
        self._check_open()
        self._check(_lib.linkrs_kill_transaction(self._handle, int(txn_id)))

    def transaction_count(self):
        self._check_open()
        count = _lib.linkrs_transaction_count(self._handle)
        if count < 0:
            raise errors.LinkrsError(_last_message())
        return count

    def transaction_list(self):
        """Active transactions as a parsed JSON list."""
        self._check_open()
        addr = _lib.linkrs_transaction_list(self._handle)
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def transaction_metrics(self):
        """Transaction metrics as a parsed JSON object."""
        self._check_open()
        addr = _lib.linkrs_transaction_metrics(self._handle)
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def label_version_history(self, space, label, is_edge=False):
        """Label version history as parsed JSON, or None when unknown."""
        self._check_open()
        addr = _lib.linkrs_label_version_history(
            self._handle, _encode_str(space), _encode_str(label), 1 if is_edge else 0
        )
        if not addr:
            return None
        return _take_json(addr)

    def applied_versions(self, space, label, is_edge=False):
        """Applied versions for a label as parsed JSON."""
        self._check_open()
        addr = _lib.linkrs_applied_versions(
            self._handle, _encode_str(space), _encode_str(label), 1 if is_edge else 0
        )
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def migration_plan(
        self,
        space,
        label,
        is_edge=False,
        from_version=0,
        to_version=0,
        expand_contract=False,
    ):
        """Generate a migration plan as a parsed JSON object."""
        self._check_open()
        addr = _lib.linkrs_migration_plan_json(
            self._handle, _encode_str(space), _encode_str(label),
            1 if is_edge else 0, int(from_version), int(to_version),
            1 if expand_contract else 0,
        )
        if not addr:
            self._check(errors.LINKRS_ERROR)
        return _take_json(addr)

    def migration_execute(self, plan):
        """Execute a migration plan (mapping or JSON string); returns a report."""
        self._check_open()
        addr = _lib.linkrs_migration_execute(
            self._handle, _encode_json_text(plan)
        )
        return _take_migration_report(addr)

    def migration_rollback(self, plan):
        """Roll back a migration plan; returns a report."""
        self._check_open()
        addr = _lib.linkrs_migration_rollback(
            self._handle, _encode_json_text(plan)
        )
        return _take_migration_report(addr)
