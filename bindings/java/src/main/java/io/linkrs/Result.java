package io.linkrs;

import java.lang.ref.Cleaner;
import java.nio.charset.StandardCharsets;
import java.util.List;
import java.util.Map;

/**
 * Owner of one native result handle; keeps its session alive.
 *
 * <p>Rows are read through the JSON shortcut. Repeating close is safe; a
 * cleaner closes handles the caller forgot.
 */
public final class Result implements AutoCloseable {
    private static final Cleaner CLEANER = Cleaner.create();

    private final Object lock = new Object();
    private long handle;
    private final Session session;
    private boolean closed;
    private final Cleaner.Cleanable cleanable;

    Result(long handle, Session session) {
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
            NativeLib.nResultFree(handle);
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
                throw new MisuseError("result is closed", 20, 0, null);
            }
            return handle;
        }
    }

    /** Number of columns. */
    public int columnCount() {
        synchronized (lock) {
            int count = NativeLib.nColumnCount(requireOpen());
            if (count < 0) {
                throw Json.failure(1, 0);
            }
            return count;
        }
    }

    /** Number of rows. */
    public int rowCount() {
        synchronized (lock) {
            int count = NativeLib.nRowCount(requireOpen());
            if (count < 0) {
                throw Json.failure(1, 0);
            }
            return count;
        }
    }

    /** Column names in order. */
    public List<String> columnNames() {
        synchronized (lock) {
            long handle = requireOpen();
            int count = NativeLib.nColumnCount(handle);
            if (count < 0) {
                throw Json.failure(1, 0);
            }
            java.util.ArrayList<String> names = new java.util.ArrayList<>(count);
            for (int i = 0; i < count; i++) {
                byte[] name = NativeLib.nColumnName(handle, i);
                if (name == null) {
                    throw Json.failure(1, session.nativeHandle());
                }
                names.add(new String(name, StandardCharsets.UTF_8));
            }
            return names;
        }
    }

    /**
     * All rows as maps via the JSON shortcut.
     *
     * <p>The engine wraps the payload as a {columns, rows, metadata}
     * envelope; the row list is returned. Cell values keep their tagged
     * serde shape.
     */
    public List<Map<String, Object>> rows() {
        synchronized (lock) {
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nResultToJson(requireOpen(), out), session.nativeHandle());
            return Json.envelopeRows(out[0]);
        }
    }

    /** One row as a map via the JSON shortcut. */
    public Map<String, Object> row(int index) {
        synchronized (lock) {
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nRowToJson(requireOpen(), index, out), session.nativeHandle());
            return Json.row(out[0]);
        }
    }

    /** linkrs_value_type_t tag of a column. */
    public int columnType(int index) {
        synchronized (lock) {
            return NativeLib.nColumnType(requireOpen(), index);
        }
    }

    /** linkrs_value_type_t tags of every column. */
    public int[] columnTypes() {
        synchronized (lock) {
            long handle = requireOpen();
            int count = NativeLib.nColumnCount(handle);
            if (count < 0) {
                throw Json.failure(1, 0);
            }
            int[] types = new int[count];
            for (int i = 0; i < count; i++) {
                types[i] = NativeLib.nColumnType(handle, i);
            }
            return types;
        }
    }

    /** Query execution time in milliseconds. */
    public long executionTimeMs() {
        synchronized (lock) {
            long[] out = new long[1];
            Json.check(NativeLib.nResultExecutionTimeMs(requireOpen(), out),
                    session.nativeHandle());
            return out[0];
        }
    }

    /** Rows scanned while producing the result. */
    public long rowsScanned() {
        synchronized (lock) {
            long[] out = new long[1];
            Json.check(NativeLib.nResultRowsScanned(requireOpen(), out), session.nativeHandle());
            return out[0];
        }
    }

    /** Whether the cell at (row, column index) is an explicit NULL. */
    public boolean cellIsNull(int row, int col) {
        synchronized (lock) {
            int flag = NativeLib.nCellIsNull(requireOpen(), row, col);
            if (flag < 0) {
                throw new MisuseError("cell index out of range", 20, 0, null);
            }
            return flag == 1;
        }
    }

    /** Integer cell by column name. */
    public long getInt(int row, String col) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nGetInt(handle, row, NativeLib.utf8(col), out),
                    session.nativeHandle());
            return out[0];
        }
    }

    /** Integer cell by column index. */
    public long getIntByIndex(int row, int col) {
        synchronized (lock) {
            long handle = requireOpen();
            long[] out = new long[1];
            Json.check(NativeLib.nGetIntByIndex(handle, row, col, out), session.nativeHandle());
            return out[0];
        }
    }

    /** Floating-point cell by column name. */
    public double getFloat(int row, String col) {
        synchronized (lock) {
            long handle = requireOpen();
            double[] out = new double[1];
            Json.check(NativeLib.nGetFloat(handle, row, NativeLib.utf8(col), out),
                    session.nativeHandle());
            return out[0];
        }
    }

    /** Floating-point cell by column index. */
    public double getFloatByIndex(int row, int col) {
        synchronized (lock) {
            long handle = requireOpen();
            double[] out = new double[1];
            Json.check(NativeLib.nGetFloatByIndex(handle, row, col, out), session.nativeHandle());
            return out[0];
        }
    }

    /** Boolean cell by column name. */
    public boolean getBool(int row, String col) {
        synchronized (lock) {
            long handle = requireOpen();
            int[] out = new int[1];
            Json.check(NativeLib.nGetBool(handle, row, NativeLib.utf8(col), out),
                    session.nativeHandle());
            return out[0] != 0;
        }
    }

    /** Boolean cell by column index. */
    public boolean getBoolByIndex(int row, int col) {
        synchronized (lock) {
            long handle = requireOpen();
            int[] out = new int[1];
            Json.check(NativeLib.nGetBoolByIndex(handle, row, col, out), session.nativeHandle());
            return out[0] != 0;
        }
    }

    /** String cell by column name. */
    public String getString(int row, String col) {
        synchronized (lock) {
            byte[] raw = NativeLib.nGetString(requireOpen(), row, NativeLib.utf8(col));
            if (raw == null) {
                throw new TypeMismatchError("cell is not a string", 19, 0, null);
            }
            return new String(raw, StandardCharsets.UTF_8);
        }
    }

    /** String cell by column index. */
    public String getStringByIndex(int row, int col) {
        synchronized (lock) {
            byte[] raw = NativeLib.nGetStringByIndex(requireOpen(), row, col);
            if (raw == null) {
                throw new TypeMismatchError("cell is not a string", 19, 0, null);
            }
            return new String(raw, StandardCharsets.UTF_8);
        }
    }

    /** Binary cell by column name as a byte array copy. */
    public byte[] getBlob(int row, String col) {
        synchronized (lock) {
            byte[] raw = NativeLib.nGetBlob(requireOpen(), row, NativeLib.utf8(col));
            if (raw == null) {
                throw new TypeMismatchError("cell is not a blob", 19, 0, null);
            }
            return raw;
        }
    }

    /** Binary cell by column index as a byte array copy. */
    public byte[] getBlobByIndex(int row, int col) {
        synchronized (lock) {
            byte[] raw = NativeLib.nGetBlobByIndex(requireOpen(), row, col);
            if (raw == null) {
                throw new TypeMismatchError("cell is not a blob", 19, 0, null);
            }
            return raw;
        }
    }
}
