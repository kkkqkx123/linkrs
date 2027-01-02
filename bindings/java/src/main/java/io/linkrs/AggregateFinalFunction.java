package io.linkrs;

/** Aggregate UDF final callback producing the aggregate value. */
@FunctionalInterface
public interface AggregateFinalFunction {
    Object finish(FunctionContext context) throws Exception;
}
