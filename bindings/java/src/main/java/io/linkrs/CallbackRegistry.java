package io.linkrs;

import java.nio.charset.StandardCharsets;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.atomic.AtomicLong;

/**
 * Java-side callback table keyed by numeric id handed to the C API as
 * user_data. JNI trampolines call the static handlers below.
 */
final class CallbackRegistry {
    private static final AtomicLong NEXT_ID = new AtomicLong(1);
    private static final ConcurrentHashMap<Long, Object> CALLBACKS = new ConcurrentHashMap<>();
    private static final ConcurrentHashMap<Long, Runnable> DESTROYERS = new ConcurrentHashMap<>();

    private CallbackRegistry() {
    }

    static long register(Object callback) {
        return register(callback, null);
    }

    static long register(Object callback, Runnable destroy) {
        long id = NEXT_ID.getAndIncrement();
        CALLBACKS.put(id, callback);
        if (destroy != null) {
            DESTROYERS.put(id, destroy);
        }
        return id;
    }

    static void unregister(long id) {
        if (id > 0) {
            CALLBACKS.remove(id);
            DESTROYERS.remove(id);
        }
    }

    /** Invoked by the native destructor: releases the callback and runs destroy once. */
    public static void handleDestroy(long id) {
        CALLBACKS.remove(id);
        Runnable destroy = DESTROYERS.remove(id);
        if (destroy != null) {
            try {
                destroy.run();
            } catch (Throwable ignored) {
                // Destructors must not throw across the native boundary.
            }
        }
    }

    private static final class AggregateCallbacks {
        private final AggregateStepFunction step;
        private final AggregateFinalFunction finish;

        AggregateCallbacks(AggregateStepFunction step, AggregateFinalFunction finish) {
            this.step = step;
            this.finish = finish;
        }
    }

    static long registerAggregate(AggregateStepFunction step, AggregateFinalFunction finish) {
        return registerAggregate(step, finish, null);
    }

    static long registerAggregate(AggregateStepFunction step, AggregateFinalFunction finish,
            Runnable destroy) {
        return register(new AggregateCallbacks(step, finish), destroy);
    }

    public static void handleScalar(long id, long contextHandle) {
        FunctionContext context = new FunctionContext(contextHandle);
        try {
            Object callback = CALLBACKS.get(id);
            if (!(callback instanceof ScalarFunction)) {
                context.setError("scalar callback not found");
                return;
            }
            Object result = ((ScalarFunction) callback).invoke(context);
            if (!context.resultSet() && !context.errorSet()) {
                context.setResult(result);
            }
        } catch (Throwable error) {
            try {
                if (!context.errorSet()) {
                    context.setError(error.toString());
                }
            } catch (Throwable ignored) {
                // Never propagate across JNI.
            }
        }
    }

    public static void handleAggregateStep(long id, long contextHandle) {
        FunctionContext context = new FunctionContext(contextHandle);
        try {
            Object callback = CALLBACKS.get(id);
            if (!(callback instanceof AggregateCallbacks)) {
                context.setError("aggregate callback not found");
                return;
            }
            ((AggregateCallbacks) callback).step.step(context);
        } catch (Throwable error) {
            try {
                if (!context.errorSet()) {
                    context.setError(error.toString());
                }
            } catch (Throwable ignored) {
                // Never propagate across JNI.
            }
        }
    }

    public static void handleAggregateFinal(long id, long contextHandle) {
        FunctionContext context = new FunctionContext(contextHandle);
        try {
            Object callback = CALLBACKS.get(id);
            if (!(callback instanceof AggregateCallbacks)) {
                context.setError("aggregate callback not found");
                return;
            }
            Object result = ((AggregateCallbacks) callback).finish.finish(context);
            if (!context.resultSet() && !context.errorSet()) {
                context.setResult(result);
            }
        } catch (Throwable error) {
            try {
                if (!context.errorSet()) {
                    context.setError(error.toString());
                }
            } catch (Throwable ignored) {
                // Never propagate across JNI.
            }
        }
    }

    public static void handleTrace(long id, byte[] sql) {
        try {
            Object callback = CALLBACKS.get(id);
            if (callback instanceof TraceHook) {
                ((TraceHook) callback).accept(
                        sql == null ? null : new String(sql, StandardCharsets.UTF_8));
            }
        } catch (Throwable ignored) {
            // Trace hooks must not affect query execution.
        }
    }

    public static boolean handleCommit(long id) {
        try {
            Object callback = CALLBACKS.get(id);
            if (callback instanceof CommitHook) {
                return ((CommitHook) callback).veto();
            }
            return false;
        } catch (Throwable error) {
            return true;
        }
    }

    public static void handleRollback(long id) {
        try {
            Object callback = CALLBACKS.get(id);
            if (callback instanceof RollbackHook) {
                ((RollbackHook) callback).accept();
            }
        } catch (Throwable ignored) {
            // Rollback hooks must not throw across JNI.
        }
    }

    public static void handleUpdate(long id, int operation, byte[] database, byte[] table,
            long rowid) {
        try {
            Object callback = CALLBACKS.get(id);
            if (callback instanceof UpdateHook) {
                String databaseName = database == null
                        ? null : new String(database, StandardCharsets.UTF_8);
                String tableName = table == null
                        ? null : new String(table, StandardCharsets.UTF_8);
                ((UpdateHook) callback).accept(operation, databaseName, tableName, rowid);
            }
        } catch (Throwable ignored) {
            // Update hooks must not affect statement execution.
        }
    }
}
