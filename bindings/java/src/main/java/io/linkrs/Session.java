package io.linkrs;

import java.lang.ref.Cleaner;
import java.nio.charset.StandardCharsets;
import java.util.HashMap;
import java.util.List;
import java.util.Map;

/**
 * Owner of one native session handle; keeps its database alive.
 *
 * <p>Close sessions before their database. Repeating close is safe; a
 * cleaner closes handles the caller forgot. A session must not be shared
 * across threads concurrently.
 */
public final class Session implements AutoCloseable {
    private static final Cleaner CLEANER = Cleaner.create();

    private final Object lock = new Object();
    private long handle;
    private final Database database;
    private boolean closed;
    private final Cleaner.Cleanable cleanable;
    private final CallbackScope callbackScope;
    private final Map<String, Long> functionCallbacks = new HashMap<>();
    private final Map<String, Long> hookCallbacks = new HashMap<>();

    Session(long handle, Database database) {
        this.handle = handle;
        this.database = database;
        this.callbackScope = new CallbackScope(handle);
        this.cleanable = CLEANER.register(this, callbackScope);
    }

    /** Repeating close is safe. */
    @Override
    public void close() {
        synchronized (lock) {
            if (closed) {
                return;
            }
            closed = true;
        }
        cleanable.clean();
        synchronized (lock) {
            handle = 0;
        }
    }

    public boolean isClosed() {
        synchronized (lock) {
            return closed;
        }
    }

    /** Register a scalar UDF for this session. */
    public void createFunction(String name, int argc, ScalarFunction function) {
        createFunction(name, argc, function, null);
    }

    /**
     * Register a scalar UDF with a destructor invoked when the function is
     * deleted, overwritten, or the session closes.
     */
    public void createFunction(String name, int argc, ScalarFunction function,
            Runnable destroy) {
        if (function == null) {
            throw new MisuseError("callback must not be null", 20, 0, null);
        }
        synchronized (lock) {
            long handle = requireOpen();
            long callbackId = callbackScope.register(function, destroy);
            int code = NativeLib.nCreateFunction(handle, NativeLib.utf8(name), argc, callbackId);
            if (code != 0) {
                callbackScope.remove(callbackId);
                Json.check(code, handle);
            }
            Long previous = functionCallbacks.put(name, callbackId);
            if (previous != null) {
                callbackScope.remove(previous);
            }
        }
    }

    /** Register an aggregate UDF for this session. */
    public void createAggregate(String name, int argc, AggregateStepFunction step,
            AggregateFinalFunction finish) {
        createAggregate(name, argc, step, finish, null);
    }

    /**
     * Register an aggregate UDF with a destructor invoked when the function is
     * deleted, overwritten, or the session closes.
     */
    public void createAggregate(String name, int argc, AggregateStepFunction step,
            AggregateFinalFunction finish, Runnable destroy) {
        if (step == null || finish == null) {
            throw new MisuseError("step and finish callbacks must not be null", 20, 0, null);
        }
        synchronized (lock) {
            long handle = requireOpen();
            long callbackId = callbackScope.registerAggregate(step, finish, destroy);
            int code = NativeLib.nCreateAggregate(handle, NativeLib.utf8(name), argc, callbackId);
            if (code != 0) {
                callbackScope.remove(callbackId);
                Json.check(code, handle);
            }
            Long previous = functionCallbacks.put(name, callbackId);
            if (previous != null) {
                callbackScope.remove(previous);
            }
        }
    }

    /** Unregister a custom function and release its Java callback. */
    public void deleteFunction(String name) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nDeleteFunction(handle, NativeLib.utf8(name)), handle);
            Long previous = functionCallbacks.remove(name);
            if (previous != null) {
                callbackScope.remove(previous);
            }
        }
    }

    /** Install or clear (null) the SQL trace callback. */
    public void setTrace(TraceHook hook) {
        synchronized (lock) {
            long handle = requireOpen();
            long newId = hook == null ? 0 : callbackScope.register(hook);
            int code = NativeLib.nSetTrace(handle, newId);
            if (code != 0) {
                if (newId != 0) {
                    callbackScope.remove(newId);
                }
                Json.check(code, handle);
            }
            replaceHook("trace", newId);
        }
    }

    /** Install or clear (null) the commit hook; returning true vetoes commit. */
    public void setCommitHook(CommitHook hook) {
        synchronized (lock) {
            long handle = requireOpen();
            long newId = hook == null ? 0 : callbackScope.register(hook);
            long oldId = NativeLib.nSetCommitHook(handle, newId);
            if (oldId != 0) {
                callbackScope.remove(oldId);
            }
            replaceHook("commit", newId);
        }
    }

    /** Install or clear (null) the rollback hook. */
    public void setRollbackHook(RollbackHook hook) {
        synchronized (lock) {
            long handle = requireOpen();
            long newId = hook == null ? 0 : callbackScope.register(hook);
            long oldId = NativeLib.nSetRollbackHook(handle, newId);
            if (oldId != 0) {
                callbackScope.remove(oldId);
            }
            replaceHook("rollback", newId);
        }
    }

    /** Install or clear (null) the update hook. */
    public void setUpdateHook(UpdateHook hook) {
        synchronized (lock) {
            long handle = requireOpen();
            long newId = hook == null ? 0 : callbackScope.register(hook);
            long oldId = NativeLib.nSetUpdateHook(handle, newId);
            if (oldId != 0) {
                callbackScope.remove(oldId);
            }
            replaceHook("update", newId);
        }
    }

    private void replaceHook(String kind, long newId) {
        Long previous = hookCallbacks.put(kind, newId);
        if (previous != null && previous != newId) {
            callbackScope.remove(previous);
        }
        if (newId == 0) {
            hookCallbacks.remove(kind);
        }
    }

    long requireOpen() {
        synchronized (lock) {
            if (closed || handle == 0) {
                throw new MisuseError("session is closed", 20, 0, null);
            }
            return handle;
        }
    }

    long nativeHandle() {
        synchronized (lock) {
            return closed ? 0 : handle;
        }
    }

    /** Switch to a graph space. */
    public void useSpace(String name) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nUseSpace(handle, NativeLib.utf8(name)), handle);
        }
    }

    /** Current graph space name, or null when unset. */
    public String currentSpace() {
        synchronized (lock) {
            byte[] name = NativeLib.nCurrentSpace(requireOpen());
            return name == null ? null : new String(name, StandardCharsets.UTF_8);
        }
    }

    /** Execute a query and return its result set. */
    public Result execute(String query) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nExecuteHandle(handle, NativeLib.utf8(query), out), handle);
            return new Result(out[0], this);
        }
    }

    /**
     * Execute a parameterized query. Params accept null, Boolean, integer
     * numbers, floating numbers, String and binary byte arrays (blobs).
     */
    public Result executeParams(String query, List<Object> params) {
        if (params == null || params.isEmpty()) {
            return execute(query);
        }
        Transaction.ParamArrays packed = Transaction.ParamArrays.pack(params);
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nExecuteParamsHandle(handle, NativeLib.utf8(query),
                    packed.types, packed.longs, packed.doubles, packed.strings, out), handle);
            return new Result(out[0], this);
        }
    }

    /** Validate a query without running it. */
    public void validateQuery(String query) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nValidateQuery(handle, NativeLib.utf8(query)), handle);
        }
    }

    /** Explain a query without running it. */
    public Result explainQuery(String query) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nExplainQueryHandle(handle, NativeLib.utf8(query), out), handle);
            return new Result(out[0], this);
        }
    }

    /** Session statistics snapshot. */
    public Statistics statistics() {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[4];
            Json.check(NativeLib.nSessionStatistics(handle, out), handle);
            return new Statistics(out[0], out[1], out[2], out[3]);
        }
    }

    /** Begin a transaction on this session. */
    public Transaction begin() {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nTxnBegin(handle, out), handle);
            return new Transaction(out[0], this);
        }
    }

    /** Begin a read-only transaction on this session. */
    public Transaction beginReadonly() {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nTxnBeginReadonly(handle, out), handle);
            return new Transaction(out[0], this);
        }
    }

    /** Begin a transaction from a config object, JSON string, or null. */
    public Transaction beginWithConfig(Object config) {
        byte[] encoded = config == null ? null
                : (config instanceof String text ? NativeLib.utf8(text) : Json.encode(config));
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nTxnBeginWithConfig(handle, encoded, out), handle);
            return new Transaction(out[0], this);
        }
    }

    /** Toggle automatic commit mode. */
    public void setAutocommit(boolean autocommit) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nSessionSetAutocommit(handle, autocommit ? 1 : 0), handle);
        }
    }

    /** Whether automatic commit mode is enabled. */
    public boolean getAutocommit() {
        synchronized (lock) {
            return NativeLib.nSessionGetAutocommit(requireOpen()) != 0;
        }
    }

    /** Store the advisory lock wait timeout in milliseconds. */
    public void busyTimeout(int timeoutMs) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nBusyTimeout(handle, timeoutMs), handle);
        }
    }

    /** Read back the advisory busy timeout in milliseconds. */
    public int busyTimeoutGet() {
        synchronized (lock) {
            int value = NativeLib.nBusyTimeoutGet(requireOpen());
            if (value < 0) {
                throw Json.failure(1, 0);
            }
            return value;
        }
    }

    /** Request cooperative cancellation of the running query. */
    public void interrupt() {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nConnectionInterrupt(handle), handle);
        }
    }

    /** Clear a previously requested interrupt. */
    public void clearInterrupt() {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nConnectionClearInterrupt(handle), handle);
        }
    }

    /** Whether an interrupt is pending on this session. */
    public boolean isInterrupted() {
        synchronized (lock) {
            int flag = NativeLib.nConnectionIsInterrupted(requireOpen());
            if (flag < 0) {
                throw Json.failure(1, 0);
            }
            return flag != 0;
        }
    }

    /** Rows affected by the most recent operation. */
    public long changes() {
        synchronized (lock) {
            return NativeLib.nSessionChanges(requireOpen());
        }
    }

    /** Cumulative rows affected by the session. */
    public long totalChanges() {
        synchronized (lock) {
            return NativeLib.nSessionTotalChanges(requireOpen());
        }
    }

    /** Most recently inserted vertex id; raises not-found when none. */
    public long lastInsertVertexId() {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nSessionLastInsertVertexId(handle, out), handle);
            return out[0];
        }
    }

    /** Most recently inserted edge id; raises not-found when none. */
    public long lastInsertEdgeId() {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nSessionLastInsertEdgeId(handle, out), handle);
            return out[0];
        }
    }

    /** Execute a query with @name parameters. */
    public Result executeNamedParams(String query, Map<String, Object> params) {
        if (params == null || params.isEmpty()) {
            return execute(query);
        }
        Transaction.NamedArrays packed = Transaction.NamedArrays.pack(params);
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nExecuteNamedParamsHandle(handle, NativeLib.utf8(query),
                    packed.names, packed.values.types, packed.values.longs,
                    packed.values.doubles, packed.values.strings, out), handle);
            return new Result(out[0], this);
        }
    }

    /** Execute a query with @name parameters and $name variable bindings. */
    public Result executeWithVariables(String query, Map<String, Object> params,
            Map<String, Object> variables) {
        Map<String, Object> p = params == null ? Map.of() : params;
        Map<String, Object> v = variables == null ? Map.of() : variables;
        if (p.isEmpty() && v.isEmpty()) {
            return execute(query);
        }
        Transaction.NamedArrays packedParams = Transaction.NamedArrays.pack(p);
        Transaction.NamedArrays packedVars = Transaction.NamedArrays.pack(v);
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nExecuteWithVariablesHandle(handle, NativeLib.utf8(query),
                    packedParams.names, packedParams.values.types, packedParams.values.longs,
                    packedParams.values.doubles, packedParams.values.strings, packedVars.names,
                    packedVars.values.types, packedVars.values.longs, packedVars.values.doubles,
                    packedVars.values.strings, out), handle);
            return new Result(out[0], this);
        }
    }

    /** Write an executed result to CSV (0) or JSONL (1); returns rows written. */
    public long exportResultToFile(Result result, String path, int format) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] rows = new long[1];
            Json.check(NativeLib.nExportResultToFile(handle, result.requireOpen(),
                    NativeLib.utf8(path), format, rows), handle);
            return rows[0];
        }
    }

    /** Create a batch inserter bound to this session. */
    public Batch batch(int batchSize) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nBatchCreate(handle, batchSize, out), handle);
            return new Batch(out[0], this);
        }
    }

    /** Create a batch inserter with the default window. */
    public Batch batch() {
        return batch(100);
    }

    /** Prepare a statement for repeated execution with {@code @name} parameters. */
    public Statement prepare(String sql) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nPrepare(handle, NativeLib.utf8(sql), out), handle);
            return new Statement(out[0], this);
        }
    }

    /** Assign a {@code $name} session variable. */
    public void setVariable(String name, Object value) {
        Transaction.ParamArrays packed =
                Transaction.ParamArrays.pack(java.util.Collections.singletonList(value));
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nSessionSetVariable(handle, NativeLib.utf8(name),
                    packed.types, packed.longs, packed.doubles, packed.strings), handle);
        }
    }

    /** Read one session variable in engine serde encoding. */
    public Object getVariable(String name) {
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nSessionGetVariable(handle, NativeLib.utf8(name), out), handle);
            return Json.value(out[0]);
        }
    }

    /** Remove a session variable; raises not-found when absent. */
    public void removeVariable(String name) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nSessionRemoveVariable(handle, NativeLib.utf8(name)), handle);
        }
    }

    /** All session variables in engine serde encoding. */
    public Map<String, Object> variables() {
        synchronized (lock) {
            byte[] json = NativeLib.nSessionVariablesSnapshot(requireOpen());
            if (json == null) {
                throw Json.failure(1, 0);
            }
            return Json.row(json);
        }
    }

    /** Search the fulltext index over {@code (tag, field)}. */
    public List<Map<String, Object>> fulltextSearch(String tag, String field, String query,
            long limit) {
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nFulltextSearch(handle, NativeLib.utf8(tag),
                    NativeLib.utf8(field), NativeLib.utf8(query), limit, out), handle);
            return Json.rowList(out[0]);
        }
    }

    private static byte[] encodedJsonArg(Object value) {
        if (value == null) {
            return NativeLib.utf8("[]");
        }
        if (value instanceof String text) {
            return NativeLib.utf8(text);
        }
        return Json.encode(value);
    }

    /** Fused fulltext + vector search over {@code (tag, field)}. */
    public List<Map<String, Object>> hybridSearch(String tag, String field, String strategy,
            float alpha, int rrfK, long perBranchLimit, long fusedLimit, Object yieldFields,
            String queryText, Object vector) {
        byte[] yieldJson = encodedJsonArg(yieldFields);
        byte[] vectorJson = encodedJsonArg(vector);
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nHybridSearch(handle, NativeLib.utf8(tag),
                    NativeLib.utf8(field), NativeLib.utf8(strategy), alpha, rrfK,
                    perBranchLimit, fusedLimit, yieldJson, NativeLib.utf8(queryText),
                    vectorJson, out), handle);
            return Json.rowList(out[0]);
        }
    }

    /** Create a vector index over {@code (tag, field)}; returns its collection name. */
    public String vectorCreateIndex(String tag, String field, long vectorSize,
            String distance) {
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nVectorCreateIndex(handle, NativeLib.utf8(tag),
                    NativeLib.utf8(field), vectorSize, NativeLib.utf8(distance), out), handle);
            return out[0] == null ? null : new String(out[0], StandardCharsets.UTF_8);
        }
    }

    /** Drop the vector index over {@code (tag, field)}. */
    public void vectorDropIndex(String tag, String field) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nVectorDropIndex(handle, NativeLib.utf8(tag),
                    NativeLib.utf8(field)), handle);
        }
    }

    /** Search the vector index over {@code (tag, field)}. */
    public List<Map<String, Object>> vectorSearch(String tag, String field, Object vector,
            long limit, float threshold) {
        byte[] vectorJson = encodedJsonArg(vector);
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nVectorSearch(handle, NativeLib.utf8(tag),
                    NativeLib.utf8(field), vectorJson, limit, threshold, out), handle);
            return Json.rowList(out[0]);
        }
    }

    /** Load a dynamic UDF extension library from path. */
    public void loadExtension(String path) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nLoadExtension(handle, NativeLib.utf8(path)), handle);
        }
    }

    /** Unload a previously loaded dynamic UDF extension by name. */
    public void unloadExtension(String name) {
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nUnloadExtension(handle, NativeLib.utf8(name)), handle);
        }
    }

    /** Reload a loaded extension; reports whether the library reloaded. */
    public boolean reloadExtension(String name) {
        synchronized (lock) {
            long handle = requireOpen();
            int[] reloaded = new int[1];
            Json.check(NativeLib.nReloadExtension(handle, NativeLib.utf8(name), reloaded), handle);
            return reloaded[0] != 0;
        }
    }

    /** All loaded extensions as decoded JSON entries. */
    public List<Map<String, Object>> listExtensions() {
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nListExtensions(handle, out), handle);
            if (out[0] == null) {
                return List.of();
            }
            return Json.rowList(out[0]);
        }
    }

    /** Install an extension from source; returns its registered name or null. */
    public String installExtension(String source) {
        synchronized (lock) {
            long handle = requireOpen();
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nInstallExtension(handle, NativeLib.utf8(source), out), handle);
            return Json.text(out[0]);
        }
    }
}
