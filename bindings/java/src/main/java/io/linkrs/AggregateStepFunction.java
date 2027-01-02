package io.linkrs;

/** Aggregate UDF step callback invoked once per input row. */
@FunctionalInterface
public interface AggregateStepFunction {
    void step(FunctionContext context) throws Exception;
}
