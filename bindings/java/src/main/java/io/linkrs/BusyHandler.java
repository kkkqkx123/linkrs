package io.linkrs;

import java.lang.ref.Cleaner;

/**
 * Owner of one native busy-handler handle.
 *
 * <p>The caller drives the retry accounting explicitly; the engine never
 * invokes the handler. Always {@link #close()} when done; a cleaner closes
 * handles the caller forgot.
 */
public final class BusyHandler implements AutoCloseable {
    private static final Cleaner CLEANER = Cleaner.create();

    private final Object lock = new Object();
    private long handle;
    private boolean closed;
    private final Cleaner.Cleanable cleanable;

    /** Create a busy handler with timeoutMs milliseconds; zero means no wait. */
    public BusyHandler(int timeoutMs) {
        NativeLib.ensureLoaded();
        long allocated = NativeLib.nBusyHandlerCreate(timeoutMs);
        if (allocated == 0) {
            String message = Json.text(NativeLib.nLastErrorText());
            if (message == null || message.isEmpty()) {
                message = "failed to allocate busy handler";
            }
            throw new LinkrsError(message, 7, 0, null);
        }
        this.handle = allocated;
        this.cleanable = CLEANER.register(this, new Releaser(allocated));
    }

    private static final class Releaser implements Runnable {
        private final long handle;

        Releaser(long handle) {
            this.handle = handle;
        }

        @Override
        public void run() {
            NativeLib.nBusyHandlerFree(handle);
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
                throw new MisuseError("busy handler is closed", 20, 0, null);
            }
            return handle;
        }
    }

    /** Record one busy wait step; true means keep waiting. */
    public boolean handle() {
        synchronized (lock) {
            return NativeLib.nBusyHandlerHandle(requireOpen()) != 0;
        }
    }

    /** Whether the busy timeout has expired. */
    public boolean isTimeout() {
        synchronized (lock) {
            return NativeLib.nBusyHandlerIsTimeout(requireOpen()) != 0;
        }
    }

    /** Number of retry steps recorded so far. */
    public long retryCount() {
        synchronized (lock) {
            return NativeLib.nBusyHandlerRetryCount(requireOpen());
        }
    }

    /** Elapsed milliseconds since creation or the last reset. */
    public long elapsedMs() {
        synchronized (lock) {
            return NativeLib.nBusyHandlerElapsedMs(requireOpen());
        }
    }

    /** Reset the retry count and elapsed timer. */
    public void reset() {
        synchronized (lock) {
            long handle = requireOpen();
            int code = NativeLib.nBusyHandlerReset(handle);
            if (code != 0) {
                throw Json.failure(code, 0);
            }
        }
    }
}
