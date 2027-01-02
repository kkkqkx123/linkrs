package io.linkrs;

import java.nio.charset.StandardCharsets;
import java.util.ArrayList;
import java.util.List;

/** Execution context passed to Java UDF callbacks; only valid during the callback. */
public final class FunctionContext {
    private final long handle;
    private boolean resultSet;
    private boolean errorSet;

    FunctionContext(long handle) {
        this.handle = handle;
    }

    public int argCount() {
        return NativeLib.nContextArgCount(handle);
    }

    public int resultType() {
        return NativeLib.nContextResultType(handle);
    }

    public long userData() {
        return NativeLib.nContextUserData(handle);
    }

    /** Read one argument: null, Boolean, Long, Double, String or byte[]. */
    public Object arg(int index) {
        int type = NativeLib.nContextArgType(handle, index);
        if (type == 5 || type == 6 || type == 7 || type == 8 || type == 9) {
            throw new MisuseError(
                    "unsupported callback argument value type: " + type, 20, 0, null);
        }
        return NativeLib.nContextGetArg(handle, index);
    }

    public List<Object> args() {
        int count = argCount();
        List<Object> values = new ArrayList<>(count);
        for (int i = 0; i < count; i++) {
            values.add(arg(i));
        }
        return values;
    }

    public void setResult(Object value) {
        int code = NativeLib.nContextSetResult(handle, value);
        if (code != 0) {
            throw new MisuseError("failed to set function result", code, 0, null);
        }
        resultSet = true;
    }

    public void setError(String message) {
        int code = NativeLib.nContextSetError(handle,
                message == null ? null : message.getBytes(StandardCharsets.UTF_8));
        if (code != 0) {
            throw new MisuseError("failed to set function error", code, 0, null);
        }
        errorSet = true;
    }

    boolean resultSet() {
        return resultSet;
    }

    boolean errorSet() {
        return errorSet;
    }
}
