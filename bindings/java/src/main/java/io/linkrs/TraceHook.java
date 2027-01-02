package io.linkrs;

/** Receives each SQL statement executed by a session. */
@FunctionalInterface
public interface TraceHook {
    void accept(String sql);
}
