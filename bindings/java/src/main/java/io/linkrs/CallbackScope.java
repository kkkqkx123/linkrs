package io.linkrs;

import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;

/** Owns native session closure together with its Java callback registrations. */
final class CallbackScope implements Runnable {
    private final long handle;
    private final Set<Long> ids = ConcurrentHashMap.newKeySet();

    CallbackScope(long handle) {
        this.handle = handle;
    }

    long register(Object callback) {
        return register(callback, null);
    }

    long register(Object callback, Runnable destroy) {
        long id = CallbackRegistry.register(callback, destroy);
        ids.add(id);
        return id;
    }

    long registerAggregate(AggregateStepFunction step, AggregateFinalFunction finish) {
        return registerAggregate(step, finish, null);
    }

    long registerAggregate(AggregateStepFunction step, AggregateFinalFunction finish,
            Runnable destroy) {
        long id = CallbackRegistry.registerAggregate(step, finish, destroy);
        ids.add(id);
        return id;
    }

    void remove(long id) {
        if (id > 0) {
            ids.remove(id);
            CallbackRegistry.unregister(id);
        }
    }

    @Override
    public void run() {
        NativeLib.nSessionClose(handle);
        for (Long id : ids) {
            CallbackRegistry.unregister(id);
        }
        ids.clear();
    }
}
