package io.linkrs;

/** Scalar UDF callback. Return a value or set it on the context. */
@FunctionalInterface
public interface ScalarFunction {
    Object invoke(FunctionContext context) throws Exception;
}
