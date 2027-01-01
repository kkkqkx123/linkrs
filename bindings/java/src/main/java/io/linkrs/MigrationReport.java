package io.linkrs;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;
import java.util.Map;

/** Outcome of executing or rolling back a migration plan. */
public final class MigrationReport {
    private final boolean success;
    private final long stepsCompleted;
    private final long rowsMigrated;
    private final List<Object> errors;

    MigrationReport(boolean success, long stepsCompleted, long rowsMigrated, List<Object> errors) {
        this.success = success;
        this.stepsCompleted = stepsCompleted;
        this.rowsMigrated = rowsMigrated;
        this.errors = Collections.unmodifiableList(new ArrayList<>(errors));
    }

    static MigrationReport fromJson(byte[] json) {
        Map<String, Object> data = Json.row(json);
        boolean success = Boolean.TRUE.equals(data.get("success"));
        long steps = data.get("steps_completed") instanceof Number n ? n.longValue() : 0L;
        long rows = data.get("rows_migrated") instanceof Number n ? n.longValue() : 0L;
        List<Object> errors = new ArrayList<>();
        if (data.get("errors") instanceof List<?> list) {
            errors.addAll(list);
        }
        return new MigrationReport(success, steps, rows, errors);
    }

    /** Whether every migration step succeeded. */
    public boolean success() {
        return success;
    }

    /** Number of completed migration steps. */
    public long stepsCompleted() {
        return stepsCompleted;
    }

    /** Number of rows migrated by the plan. */
    public long rowsMigrated() {
        return rowsMigrated;
    }

    /** Recorded error entries; empty when none were reported. */
    public List<Object> errors() {
        return errors;
    }
}
