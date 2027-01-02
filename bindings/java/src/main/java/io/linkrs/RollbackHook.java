package io.linkrs;

/** Invoked when a transaction rolls back. */
@FunctionalInterface
public interface RollbackHook {
    void accept();
}
