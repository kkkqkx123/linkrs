package io.linkrs;

import java.lang.ref.Cleaner;

/**
 * Owner of one native configuration handle.
 *
 * <p>The handle is only used to open a database; tuning setters arrive with
 * the extended binding tier. Always {@link #close()} when done; a cleaner
 * closes handles the caller forgot.
 */
public final class Config implements AutoCloseable {
    private static final Cleaner CLEANER = Cleaner.create();

    private final Object lock = new Object();
    private long handle;
    private boolean closed;
    private final Cleaner.Cleanable cleanable;

    private Config(long handle) {
        if (handle == 0) {
            throw new LinkrsError(Json.text(NativeLib.nLastErrorText()), 7, 0, null);
        }
        this.handle = handle;
        this.cleanable = CLEANER.register(this, new Releaser(handle));
    }

    private static final class Releaser implements Runnable {
        private long handle;

        Releaser(long handle) {
            this.handle = handle;
        }

        @Override
        public void run() {
            if (handle != 0) {
                NativeLib.nConfigFree(handle);
            }
        }
    }

    /** Default configuration. */
    public static Config create() {
        NativeLib.ensureLoaded();
        return new Config(NativeLib.nConfigNew());
    }

    /** Configuration loaded from a file. */
    public static Config forFile(String path) {
        NativeLib.ensureLoaded();
        return new Config(NativeLib.nConfigFile(NativeLib.utf8(path)));
    }

    /** In-memory configuration. */
    public static Config memory() {
        NativeLib.ensureLoaded();
        return new Config(NativeLib.nConfigMemory());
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
                throw new MisuseError("config is closed", 20, 0, null);
            }
            return handle;
        }
    }

    /** Cache size in megabytes. */
    public void setCacheSize(int sizeMb) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetCacheSize(requireOpen(), sizeMb), 0);
        }
    }

    /** Default timeout in milliseconds. */
    public void setTimeout(int timeoutMs) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetTimeout(requireOpen(), timeoutMs), 0);
        }
    }

    /** Open the database read-only. */
    public void setReadOnly(boolean readOnly) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetReadOnly(requireOpen(), readOnly ? 1 : 0), 0);
        }
    }

    /** Create the database when the path is absent. */
    public void setCreateIfMissing(boolean create) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetCreateIfMissing(requireOpen(), create ? 1 : 0), 0);
        }
    }

    /** Enable write-ahead logging. */
    public void setEnableWal(boolean enable) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetEnableWal(requireOpen(), enable ? 1 : 0), 0);
        }
    }

    /** Request a final checkpoint when the database closes. */
    public void setCheckpointOnClose(boolean enable) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetCheckpointOnClose(requireOpen(), enable ? 1 : 0), 0);
        }
    }

    /** Sync mode: 0=Full, 1=Normal, 2=Off. */
    public void setSyncMode(int mode) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetSyncMode(requireOpen(), mode), 0);
        }
    }

    /** Enable the vector subsystem. */
    public void setVectorEnabled(boolean enable) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetVectorEnabled(requireOpen(), enable ? 1 : 0), 0);
        }
    }

    /** Local vector engine data directory. */
    public void setVectorLocalDir(String directory) {
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetVectorLocalDir(requireOpen(),
                    NativeLib.utf8(directory)), 0);
        }
    }

    /** Remote Qdrant engine configuration as a JSON document or value. */
    public void setVectorQdrant(Object client) {
        byte[] encoded = client instanceof String text
                ? NativeLib.utf8(text)
                : Json.encode(client);
        synchronized (lock) {
            Json.check(NativeLib.nConfigSetVectorQdrant(requireOpen(), encoded), 0);
        }
    }

    /** Whether the configuration targets an in-memory database. */
    public boolean isMemory() {
        synchronized (lock) {
            int flag = NativeLib.nConfigIsMemory(requireOpen());
            if (flag < 0) {
                throw Json.failure(20, 0);
            }
            return flag != 0;
        }
    }

    /** Configured database path, or null for in-memory configurations. */
    public String getPath() {
        synchronized (lock) {
            return Json.text(NativeLib.nConfigGetPath(requireOpen()));
        }
    }
}
