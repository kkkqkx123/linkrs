package io.linkrs;

/** Receives data modification notifications. */
@FunctionalInterface
public interface UpdateHook {
    void accept(int operation, String database, String table, long rowid);
}
