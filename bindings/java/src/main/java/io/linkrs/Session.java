package io.linkrs;

import java.lang.ref.Cleaner;
import java.nio.charset.StandardCharsets;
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

    Session(long handle, Database database) {
        this.handle = handle;
        this.database = database;
        this.cleanable = CLEANER.register(this, new Releaser(handle));
    }

    private static final class Releaser implements Runnable {
        private final long handle;

        Releaser(long handle) {
            this.handle = handle;
        }

        @Override
        public void run() {
            NativeLib.nSessionClose(handle);
        }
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
     * numbers, floating numbers, String and raw UTF-8 byte arrays.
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
}
