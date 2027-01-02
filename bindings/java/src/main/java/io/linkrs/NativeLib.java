package io.linkrs;

import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;

/**
 * Thin JNI declarations over the Linkrs C API plus library location.
 *
 * <p>All text crosses as UTF-8 bytes (never modified UTF-8): every string
 * parameter is a {@code byte[]} and every JSON output is a {@code byte[][]}
 * out slot holding standard UTF-8. Null means absent, matching the C rule
 * that null inputs are borrowed and outputs are allocated by the library.
 */
final class NativeLib {
    private NativeLib() {
    }

    static {
        load();
    }

    static void ensureLoaded() {
        // Loading happens in the static initializer; the call keeps the reference.
    }

    private static void load() {
        List<String> tried = new ArrayList<>();
        String explicitBridge = firstNonBlank(
                System.getProperty("linkrs.jni.lib"), System.getenv("LINKRS_JNI_LIB"));
        if (explicitBridge != null) {
            tried.add(explicitBridge);
            preloadRustLib();
            System.load(explicitBridge);
            return;
        }
        Path userDir = Paths.get(System.getProperty("user.dir", ".")).toAbsolutePath();
        Path workspace = userDir.resolve("../../").normalize();
        for (String profile : new String[]{"debug", "release"}) {
            for (String name : bridgeNames()) {
                Path candidate = workspace.resolve("target").resolve(profile).resolve(name);
                tried.add(candidate.toString());
                if (Files.isRegularFile(candidate)) {
                    preloadRustLib();
                    System.load(candidate.toString());
                    return;
                }
            }
        }
        preloadRustLib();
        try {
            System.loadLibrary("linkrs_jni");
            return;
        } catch (UnsatisfiedLinkError first) {
            throw new UnsatisfiedLinkError(
                    "liblinkrs_jni not found; build it with scripts/build-native.sh after "
                            + "`cargo build --features c_api`, then set LINKRS_JNI_LIB, "
                            + "use -Dlinkrs.jni.lib=<path>, or rely on java.library.path. "
                            + "Tried: " + String.join(", ", tried)
                            + ". Original: " + first.getMessage());
        }
    }

    private static void preloadRustLib() {
        String explicit = System.getenv("LINKRS_LIB");
        if (explicit != null && !explicit.isBlank()) {
            System.load(explicit);
        }
    }

    private static String firstNonBlank(String first, String second) {
        if (first != null && !first.isBlank()) {
            return first;
        }
        if (second != null && !second.isBlank()) {
            return second;
        }
        return null;
    }

    private static String[] bridgeNames() {
        String os = System.getProperty("os.name", "").toLowerCase();
        if (os.contains("mac")) {
            return new String[]{"liblinkrs_jni.dylib"};
        }
        if (os.contains("win")) {
            return new String[]{"linkrs_jni.dll"};
        }
        return new String[]{"liblinkrs_jni.so"};
    }

    static byte[] utf8(String text) {
        return text == null ? null : text.getBytes(StandardCharsets.UTF_8);
    }

    static native int nOpen(byte[] pathUtf8, long[] handleOut);

    static native int nOpenMemory(long[] handleOut);

    static native int nOpenWithConfig(long config, long[] handleOut);

    static native int nClose(long db);

    static native int nErrcode(long db);

    static native byte[] nLibversion();

    static native byte[] nLastErrorText();

    static native long nConfigNew();

    static native long nConfigFile(byte[] pathUtf8);

    static native long nConfigMemory();

    static native int nConfigFree(long config);

    static native int nConfigSetCacheSize(long config, int sizeMb);

    static native int nConfigSetTimeout(long config, int timeoutMs);

    static native int nConfigSetReadOnly(long config, int readOnly);

    static native int nConfigSetCreateIfMissing(long config, int create);

    static native int nConfigSetEnableWal(long config, int enable);

    static native int nConfigSetCheckpointOnClose(long config, int enable);

    static native int nConfigSetSyncMode(long config, int mode);

    static native int nConfigSetVectorEnabled(long config, int enable);

    static native int nConfigSetVectorLocalDir(long config, byte[] dirUtf8);

    static native int nConfigSetVectorQdrant(long config, byte[] clientJson);

    static native int nConfigIsMemory(long config);

    static native byte[] nConfigGetPath(long config);

    static native byte[] nConfigGetValue(long db, byte[] section, byte[] key);

    static native int nConfigUpdateValue(long db, byte[] section, byte[] key, byte[] value);

    static native int nConfigResetValue(long db, byte[] section, byte[] key);

    static native int nConfigBulkUpdate(long db, byte[] updatesJson);

    static native byte[] nDatabaseOverview(long db);

    static native int nExportToFile(long db, byte[] query, byte[] path, int format,
            long[] rowsOut);

    static native int nExportResultToFile(long session, long result, byte[] path, int format,
            long[] rowsOut);

    static native int nKillTransaction(long db, long txnId);

    static native int nTransactionCount(long db);

    static native byte[] nTransactionList(long db);

    static native byte[] nTransactionMetrics(long db);

    static native byte[] nLabelVersionHistory(long db, byte[] space, byte[] label, int isEdge);

    static native byte[] nAppliedVersions(long db, byte[] space, byte[] label, int isEdge);

    static native int nSessionCreate(long db, long[] handleOut);

    static native int nSessionClose(long session);

    static native int nUseSpace(long session, byte[] space);

    static native byte[] nCurrentSpace(long session);

    static native int nSessionSetAutocommit(long session, int autocommit);

    static native int nSessionGetAutocommit(long session);

    static native int nBusyTimeout(long session, int timeoutMs);

    static native int nBusyTimeoutGet(long session);

    static native int nConnectionInterrupt(long session);

    static native int nConnectionClearInterrupt(long session);

    static native int nConnectionIsInterrupted(long session);

    static native long nSessionChanges(long session);

    static native long nSessionTotalChanges(long session);

    static native int nSessionLastInsertVertexId(long session, long[] idOut);

    static native int nSessionLastInsertEdgeId(long session, long[] idOut);

    static native int nSessionStatistics(long session, long[] out4);

    static native int nErrorOffset(long session);

    static native int nExtendedErrcode(long session);

    static native int nExecuteHandle(long session, byte[] query, long[] handleOut);

    static native int nExecuteParamsHandle(long session, byte[] query, int[] types, long[] longs,
            double[] doubles, byte[][] strings, long[] handleOut);

    static native int nExecuteNamedParamsHandle(long session, byte[] query, byte[][] names,
            int[] types, long[] longs, double[] doubles, byte[][] strings, long[] handleOut);

    static native int nExecuteWithVariablesHandle(long session, byte[] query,
            byte[][] paramNames, int[] paramTypes, long[] paramLongs, double[] paramDoubles,
            byte[][] paramStrings, byte[][] varNames, int[] varTypes, long[] varLongs,
            double[] varDoubles, byte[][] varStrings, long[] handleOut);

    static native int nValidateQuery(long session, byte[] query);

    static native int nExplainQueryHandle(long session, byte[] query, long[] handleOut);

    static native int nResultFree(long result);

    static native int nColumnCount(long result);

    static native int nRowCount(long result);

    static native byte[] nColumnName(long result, int index);

    static native int nColumnType(long result, int index);

    static native int nResultExecutionTimeMs(long result, long[] out);

    static native int nResultRowsScanned(long result, long[] out);

    static native int nRowToJson(long result, int row, byte[][] out);

    static native int nResultToJson(long result, byte[][] out);

    static native int nTxnBegin(long session, long[] handleOut);

    static native int nTxnBeginReadonly(long session, long[] handleOut);

    static native int nTxnBeginWithConfig(long session, byte[] configJson, long[] handleOut);

    static native int nTxnExecuteHandle(long txn, byte[] query, long[] handleOut);

    static native int nTxnExecuteParamsHandle(long txn, byte[] query, int[] types, long[] longs,
            double[] doubles, byte[][] strings, long[] handleOut);

    static native int nTxnExecuteNamedParamsHandle(long txn, byte[] query, byte[][] names,
            int[] types, long[] longs, double[] doubles, byte[][] strings, long[] handleOut);

    static native int nTxnExecuteWithVariablesHandle(long txn, byte[] query,
            byte[][] paramNames, int[] paramTypes, long[] paramLongs, double[] paramDoubles,
            byte[][] paramStrings, byte[][] varNames, int[] varTypes, long[] varLongs,
            double[] varDoubles, byte[][] varStrings, long[] handleOut);

    static native int nTxnCommit(long txn);

    static native int nTxnRollback(long txn);

    static native void nTxnFree(long txn);

    static native long nTxnSavepoint(long txn, byte[] name);

    static native int nTxnReleaseSavepoint(long txn, long id);

    static native int nTxnRollbackToSavepoint(long txn, long id);

    static native int nTxnInfo(long txn, byte[][] out);

    static native int nTxnListSavepoints(long txn, byte[][] out);

    static native long nTxnFindSavepoint(long txn, byte[] name);

    static native int nCreateSpace(long db, byte[] name, int partitions, int replicas,
            byte[] vidType, byte[] comment);

    static native int nDropSpace(long db, byte[] name);

    static native byte[] nListSpaces(long db);

    static native byte[] nGetSpace(long db, byte[] name);

    static native int nCreateTag(long db, byte[] space, byte[] name, byte[] propertiesJson);

    static native int nDropTag(long db, byte[] space, byte[] name);

    static native byte[] nListTags(long db, byte[] space);

    static native byte[] nGetTag(long db, byte[] space, byte[] name);

    static native int nCreateEdgeType(long db, byte[] space, byte[] name, byte[] propertiesJson);

    static native int nDropEdgeType(long db, byte[] space, byte[] name);

    static native byte[] nListEdgeTypes(long db, byte[] space);

    static native byte[] nGetEdgeType(long db, byte[] space, byte[] name);

    static native int nBatchCreate(long session, int batchSize, long[] handleOut);

    static native int nBatchFree(long batch);

    static native int nBatchAddVertex(long batch, byte[] tag, int[] types, long[] longs,
            double[] doubles, byte[][] strings);

    static native int nBatchAddVertices(long batch, byte[] tag, int[] types, long[] longs,
            double[] doubles, byte[][] strings);

    static native int nBatchAddEdge(long batch, byte[] edgeType,
            int[] srcTypes, long[] srcLongs, double[] srcDoubles, byte[][] srcStrings,
            int[] dstTypes, long[] dstLongs, double[] dstDoubles, byte[][] dstStrings);

    static native int nBatchAddEdges(long batch, byte[] edgeType,
            int[] srcTypes, long[] srcLongs, double[] srcDoubles, byte[][] srcStrings,
            int[] dstTypes, long[] dstLongs, double[] dstDoubles, byte[][] dstStrings);

    static native int nBatchExecute(long batch);

    static native int nBatchVerticesInserted(long batch, int[] out);

    static native int nBatchEdgesInserted(long batch, int[] out);

    static native int nBatchBufferedVertices(long batch);

    static native int nBatchBufferedEdges(long batch);

    static native int nBatchResultJson(long batch, byte[][] out);

    static native int nPrepare(long session, byte[] sql, long[] handleOut);

    static native int nStmtBind(long stmt, byte[] name, int[] types, long[] longs,
            double[] doubles, byte[][] strings);

    static native int nStmtClearBindings(long stmt);

    static native int nStmtReset(long stmt);

    static native int nStmtExecute(long stmt, long[] handleOut);

    static native int nStmtExecuteUpdate(long stmt, long[] out);

    static native int nStmtParamCount(long stmt, int[] out);

    static native byte[] nStmtParamName(long stmt, int index);

    static native int nStmtExecuteRepeated(long stmt, byte[] batchesJson, long[] out);

    static native int nStmtBindMany(long stmt, byte[][] names, int[] types, long[] longs,
            double[] doubles, byte[][] strings);

    static native byte[] nStmtQuery(long stmt);

    static native void nStmtFree(long stmt);

    static native int nSessionSetVariable(long session, byte[] name, int[] types, long[] longs,
            double[] doubles, byte[][] strings);

    static native int nSessionRemoveVariable(long session, byte[] name);

    static native int nSessionGetVariable(long session, byte[] name, byte[][] out);

    static native byte[] nSessionVariablesSnapshot(long session);

    static native int nFulltextSearch(long session, byte[] tag, byte[] field, byte[] query,
            long limit, byte[][] out);

    static native int nHybridSearch(long session, byte[] tag, byte[] field, byte[] strategy,
            float alpha, int rrfK, long perBranchLimit, long fusedLimit,
            byte[] yieldFieldsJson, byte[] queryText, byte[] vectorJson, byte[][] out);

    static native int nVectorCreateIndex(long session, byte[] tag, byte[] field,
            long vectorSize, byte[] distance, byte[][] outCollection);

    static native int nVectorDropIndex(long session, byte[] tag, byte[] field);

    static native int nVectorSearch(long session, byte[] tag, byte[] field, byte[] vectorJson,
            long limit, float threshold, byte[][] out);

    static native byte[] nMigrationPlanJson(long db, byte[] space, byte[] label, int isEdge,
            long fromVersion, long toVersion, int expandContract);

    static native int nMigrationExecute(long db, byte[] planJson, byte[][] out);

    static native int nMigrationRollback(long db, byte[] planJson, byte[][] out);

    static native int nCellIsNull(long result, int row, int col);

    static native int nGetInt(long result, int row, byte[] col, long[] out);

    static native int nGetIntByIndex(long result, int row, int col, long[] out);

    static native int nGetFloat(long result, int row, byte[] col, double[] out);

    static native int nGetFloatByIndex(long result, int row, int col, double[] out);

    static native int nGetBool(long result, int row, byte[] col, int[] out);

    static native int nGetBoolByIndex(long result, int row, int col, int[] out);

    static native byte[] nGetString(long result, int row, byte[] col);

    static native byte[] nGetStringByIndex(long result, int row, int col);

    static native byte[] nGetBlob(long result, int row, byte[] col);

    static native byte[] nGetBlobByIndex(long result, int row, int col);

    static native int nLoadExtension(long session, byte[] path);

    static native int nUnloadExtension(long session, byte[] name);

    static native int nReloadExtension(long session, byte[] name, int[] reloadedOut);

    static native int nListExtensions(long session, byte[][] out);

    static native int nInstallExtension(long session, byte[] source, byte[][] out);

    static native long nBusyHandlerCreate(int timeoutMs);

    static native int nBusyHandlerFree(long handler);

    static native int nBusyHandlerHandle(long handler);

    static native int nBusyHandlerIsTimeout(long handler);

    static native long nBusyHandlerRetryCount(long handler);

    static native long nBusyHandlerElapsedMs(long handler);

    static native int nBusyHandlerReset(long handler);

    static native int nCreateFunction(long session, byte[] name, int argc, long callbackId);

    static native int nCreateAggregate(long session, byte[] name, int argc, long callbackId);

    static native int nDeleteFunction(long session, byte[] name);

    static native int nSetTrace(long session, long callbackId);

    static native long nSetCommitHook(long session, long callbackId);

    static native long nSetRollbackHook(long session, long callbackId);

    static native long nSetUpdateHook(long session, long callbackId);

    static native int nContextArgCount(long context);

    static native int nContextResultType(long context);

    static native long nContextUserData(long context);

    static native int nContextArgType(long context, int index);

    static native Object nContextGetArg(long context, int index);

    static native int nContextSetResult(long context, Object value);

    static native int nContextSetError(long context, byte[] messageUtf8);
}
