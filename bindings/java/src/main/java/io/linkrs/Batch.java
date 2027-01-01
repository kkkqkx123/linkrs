package io.linkrs;

import java.lang.ref.Cleaner;
import java.util.Collections;
import java.util.List;

/**
 * Owner of one native batch inserter handle; keeps its session alive.
 *
 * <p>Vertices and edges buffer inside the handle and flush automatically at
 * the batch window; {@link #execute()} flushes the remainder. Close the
 * batch before closing its session. Repeating close is safe; a cleaner
 * closes handles the caller forgot.
 */
public final class Batch implements AutoCloseable {
    private static final Cleaner CLEANER = Cleaner.create();

    private final Object lock = new Object();
    private long handle;
    private final Session session;
    private boolean closed;
    private final Cleaner.Cleanable cleanable;

    Batch(long handle, Session session) {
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
            NativeLib.nBatchFree(handle);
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
                throw new MisuseError("batch is closed", 20, 0, null);
            }
            return handle;
        }
    }

    /** Buffer one vertex id under a single tag. */
    public void addVertex(Object vid, String tag) {
        Transaction.ParamArrays packed =
                Transaction.ParamArrays.pack(Collections.singletonList(vid));
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nBatchAddVertex(handle, NativeLib.utf8(tag), packed.types,
                    packed.longs, packed.doubles, packed.strings), session.nativeHandle());
        }
    }

    /** Buffer many vertex ids under one tag, in order. */
    public void addVertices(List<Object> vids, String tag) {
        List<Object> items = vids == null ? List.of() : vids;
        Transaction.ParamArrays packed = Transaction.ParamArrays.pack(items);
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nBatchAddVertices(handle, NativeLib.utf8(tag), packed.types,
                    packed.longs, packed.doubles, packed.strings), session.nativeHandle());
        }
    }

    /** Buffer one edge between two vertex ids. */
    public void addEdge(Object srcVid, Object dstVid, String edgeType) {
        Transaction.ParamArrays src =
                Transaction.ParamArrays.pack(Collections.singletonList(srcVid));
        Transaction.ParamArrays dst =
                Transaction.ParamArrays.pack(Collections.singletonList(dstVid));
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nBatchAddEdge(handle, NativeLib.utf8(edgeType),
                    src.types, src.longs, src.doubles, src.strings,
                    dst.types, dst.longs, dst.doubles, dst.strings), session.nativeHandle());
        }
    }

    /** Buffer edges from parallel source and destination lists. */
    public void addEdges(List<Object> srcVids, List<Object> dstVids, String edgeType) {
        List<Object> sources = srcVids == null ? List.of() : srcVids;
        List<Object> targets = dstVids == null ? List.of() : dstVids;
        if (sources.size() != targets.size()) {
            throw new MisuseError("source and destination counts differ", 20, 0, null);
        }
        Transaction.ParamArrays src = Transaction.ParamArrays.pack(sources);
        Transaction.ParamArrays dst = Transaction.ParamArrays.pack(targets);
        synchronized (lock) {
            long handle = requireOpen();
            Json.check(NativeLib.nBatchAddEdges(handle, NativeLib.utf8(edgeType),
                    src.types, src.longs, src.doubles, src.strings,
                    dst.types, dst.longs, dst.doubles, dst.strings), session.nativeHandle());
        }
    }

    /** Flush all buffered vertices and edges. */
    public void execute() {
        synchronized (lock) {
            Json.check(NativeLib.nBatchExecute(requireOpen()), session.nativeHandle());
        }
    }

    /** Number of vertices inserted so far. */
    public int verticesInserted() {
        synchronized (lock) {
            int[] out = new int[1];
            Json.check(NativeLib.nBatchVerticesInserted(requireOpen(), out),
                    session.nativeHandle());
            return out[0];
        }
    }

    /** Number of edges inserted so far. */
    public int edgesInserted() {
        synchronized (lock) {
            int[] out = new int[1];
            Json.check(NativeLib.nBatchEdgesInserted(requireOpen(), out), session.nativeHandle());
            return out[0];
        }
    }

    /** Number of vertices waiting to be flushed. */
    public int bufferedVertices() {
        synchronized (lock) {
            int count = NativeLib.nBatchBufferedVertices(requireOpen());
            if (count < 0) {
                throw Json.failure(1, session.nativeHandle());
            }
            return count;
        }
    }

    /** Number of edges waiting to be flushed. */
    public int bufferedEdges() {
        synchronized (lock) {
            int count = NativeLib.nBatchBufferedEdges(requireOpen());
            if (count < 0) {
                throw Json.failure(1, session.nativeHandle());
            }
            return count;
        }
    }

    /** Batch counters and recorded errors as a map. */
    public java.util.Map<String, Object> result() {
        synchronized (lock) {
            byte[][] out = new byte[1][];
            Json.check(NativeLib.nBatchResultJson(requireOpen(), out), session.nativeHandle());
            return Json.row(out[0]);
        }
    }
}
