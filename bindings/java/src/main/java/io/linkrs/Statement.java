package io.linkrs;

import java.lang.ref.Cleaner;
import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;

/**
 * Owner of one native prepared statement handle; keeps its session alive.
 *
 * <p>Statements must be closed before their session. Repeating close is safe;
 * a cleaner closes handles the caller forgot.
 */
public final class Statement implements AutoCloseable {
    private static final Cleaner CLEANER = Cleaner.create();

    private final Object lock = new Object();
    private long handle;
    private final Session session;
    private boolean closed;
    private final Cleaner.Cleanable cleanable;

    Statement(long handle, Session session) {
        this.handle = handle;
        this.session = session;
        this.cleanable = CLEANER.register(this, new Releaser(handle));
    }

    private static final class Releaser implements Runnable {
        private final long handle;

        Releaser(long handle) {
            this.handle = handle;
        }

        @Override
        public void run() {
            NativeLib.nStmtFree(handle);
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

    private long requireOpen() {
        synchronized (lock) {
            if (closed || handle == 0) {
                throw new MisuseError("statement is closed", 20, 0, null);
            }
            return handle;
        }
    }

    /** Bind one {@code @name} parameter; rebinding replaces the old value. */
    public void bind(String name, Object value) {
        Transaction.ParamArrays packed =
                Transaction.ParamArrays.pack(Collections.singletonList(value));
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nStmtBind(handle, NativeLib.utf8(name), packed.types,
                    packed.longs, packed.doubles, packed.strings), session.nativeHandle());
        }
    }

    /** Merge a map of {@code @name} bindings into the statement. */
    public void bindMany(Map<String, Object> params) {
        if (params == null || params.isEmpty()) {
            return;
        }
        Transaction.NamedArrays packed = Transaction.NamedArrays.pack(params);
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nStmtBindMany(handle, packed.names, packed.values.types,
                    packed.values.longs, packed.values.doubles, packed.values.strings),
                    session.nativeHandle());
        }
    }

    /** Remove every bound parameter. */
    public void clearBindings() {
        synchronized (lock) {
            Json.check(NativeLib.nStmtClearBindings(requireOpen()), session.nativeHandle());
        }
    }

    /** Reset the statement for re-execution. */
    public void reset() {
        synchronized (lock) {
            Json.check(NativeLib.nStmtReset(requireOpen()), session.nativeHandle());
        }
    }

    /** Execute with the current bindings. */
    public Result execute() {
        synchronized (lock) {
            long[] out = new long[1];
            Json.check(NativeLib.nStmtExecute(requireOpen(), out), session.nativeHandle());
            return new Result(out[0], session);
        }
    }

    /** Execute and return the number of rows returned. */
    public long executeUpdate() {
        synchronized (lock) {
            long[] out = new long[1];
            Json.check(NativeLib.nStmtExecuteUpdate(requireOpen(), out), session.nativeHandle());
            return out[0];
        }
    }

    /** Number of distinct {@code @name} parameters. */
    public int paramCount() {
        synchronized (lock) {
            int[] out = new int[1];
            Json.check(NativeLib.nStmtParamCount(requireOpen(), out), session.nativeHandle());
            return out[0];
        }
    }

    /** Parameter name at a zero-based index, or null when out of range. */
    public String paramName(int index) {
        synchronized (lock) {
            byte[] raw = NativeLib.nStmtParamName(requireOpen(), index);
            return raw == null ? null : new String(raw, StandardCharsets.UTF_8);
        }
    }

    /** Every parameter name in prepare-text order. */
    public List<String> paramNames() {
        List<String> names = new ArrayList<>();
        int count = paramCount();
        for (int i = 0; i < count; i++) {
            String name = paramName(i);
            if (name != null) {
                names.add(name);
            }
        }
        return names;
    }

    /** Execute once per parameter object; returns total rows returned. */
    public long executeRepeated(Object batches) {
        byte[] encoded = batches instanceof String text
                ? NativeLib.utf8(text) : Json.encode(batches);
        synchronized (lock) {
            long[] out = new long[1];
            Json.check(NativeLib.nStmtExecuteRepeated(requireOpen(), encoded, out),
                    session.nativeHandle());
            return out[0];
        }
    }

    /** SQL text the statement was prepared from. */
    public String query() {
        synchronized (lock) {
            byte[] raw = NativeLib.nStmtQuery(requireOpen());
            return raw == null ? null : new String(raw, StandardCharsets.UTF_8);
        }
    }
}
