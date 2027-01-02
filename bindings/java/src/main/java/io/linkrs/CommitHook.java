package io.linkrs;

/** Commit hook; returning true vetoes the commit. */
@FunctionalInterface
public interface CommitHook {
    boolean veto();
}
