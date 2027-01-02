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
        long id = CallbackRegistry.register(callback);
        ids.add(id);
        return id;
    }

    long registerAggregate(AggregateStepFunction step, AggregateFinalFunction finish) {
        long id = CallbackRegistry.registerAggregate(step, finish);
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
