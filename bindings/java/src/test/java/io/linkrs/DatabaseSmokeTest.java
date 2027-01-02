package io.linkrs;

import java.util.List;
import java.util.Map;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;

import static org.junit.jupiter.api.Assertions.assertArrayEquals;
import static org.junit.jupiter.api.Assertions.assertEquals;
import static org.junit.jupiter.api.Assertions.assertFalse;
import static org.junit.jupiter.api.Assertions.assertNotNull;
import static org.junit.jupiter.api.Assertions.assertNull;
import static org.junit.jupiter.api.Assertions.assertThrows;
import static org.junit.jupiter.api.Assertions.assertTrue;

/** Smoke coverage for the JNI binding against a fresh database. */
class DatabaseSmokeTest {
    private Database db;

    @BeforeEach
    void open() {
        db = Database.openMemory();
    }

    @AfterEach
    void close() {
        if (db != null) {
            db.close();
        }
    }

    private static Map<String, Object> props(String name, String dataType) {
        Map<String, Object> fields = new java.util.HashMap<>();
        fields.put("name", name);
        fields.put("data_type", dataType);
        fields.put("nullable", true);
        fields.put("default", null);
        fields.put("comment", null);
        return fields;
    }

    @Test
    void lifecycle() {
        assertTrue(Database.libversion() != null && !Database.libversion().isEmpty());
        assertEquals(0, db.lastCode());

        db.createSpace("g");
        assertEquals(List.of("g"), db.listSpaces());
        assertNotNull(db.getSpace("g"));
        assertNull(db.getSpace("missing"));

        db.createTag("g", "user", List.of(props("name", "String")));
        assertEquals(List.of("user"), db.listTags("g"));
        assertNotNull(db.getTag("g", "user"));
        db.createEdgeType("g", "knows", List.of(props("since", "BigInt")));
        assertEquals(List.of("knows"), db.listEdgeTypes("g"));
        assertNotNull(db.getEdgeType("g", "knows"));

        try (Session session = db.session()) {
            session.useSpace("g");
            assertEquals("g", session.currentSpace());
            session.validateQuery("SHOW SPACES");

            try (Result result = session.execute("SHOW SPACES")) {
                assertTrue(result.rowCount() >= 1);
                assertTrue(!result.columnNames().isEmpty());
                List<Map<String, Object>> rows = result.rows();
                assertEquals(result.rowCount(), rows.size());
                assertEquals(rows.get(0), result.row(0));
            }

            try (Result explained = session.explainQuery("SHOW SPACES")) {
                assertTrue(explained.rowCount() >= 0);
            }

            assertNotNull(session.statistics());

            try (Transaction txn = session.begin()) {
                try (Result inner = txn.execute("SHOW SPACES")) {
                    assertTrue(inner.rowCount() >= 1);
                }
                long save = txn.savepoint("sp1");
                txn.rollbackToSavepoint(save);
                txn.releaseSavepoint(save);
                txn.commit();
                assertThrows(MisuseError.class, txn::commit);
            }

            try (Transaction ro = session.beginReadonly()) {
                ro.rollback();
            }
        }

        db.dropEdgeType("g", "knows");
        db.dropTag("g", "user");
        db.dropSpace("g");
        assertEquals(List.of(), db.listSpaces());
    }

    @Test
    void cellAccessorsBlobExtensionsAndBusyHandler() {
        try (Session session = db.session()) {
            try (Result result = session.execute(
                    "RETURN 1 AS n, 1.5 AS f, true AS b, 'hi' AS s")) {
                assertFalse(result.cellIsNull(0, 0));
                assertEquals(1L, result.getInt(0, "n"));
                assertEquals(1L, result.getIntByIndex(0, 0));
                assertEquals(1.5, result.getFloat(0, "f"));
                assertEquals(1.5, result.getFloatByIndex(0, 1));
                assertTrue(result.getBool(0, "b"));
                assertTrue(result.getBoolByIndex(0, 2));
                assertEquals("hi", result.getString(0, "s"));
                assertEquals("hi", result.getStringByIndex(0, 3));
                assertThrows(TypeMismatchError.class, () -> result.getInt(0, "s"));
                assertThrows(TypeMismatchError.class, () -> result.getString(0, "n"));
                assertThrows(MisuseError.class, () -> result.cellIsNull(9, 0));
            }

            try (Result nullResult = session.executeParams(
                    "RETURN @param_0 AS v", java.util.Arrays.asList((Object) null))) {
                assertTrue(nullResult.cellIsNull(0, 0));
            }

            byte[] payload = new byte[]{0x00, 0x01, (byte) 0xff, 0x62, 0x69, 0x6e};
            try (Result blobResult = session.executeParams(
                    "RETURN @param_0 AS blob", List.of(payload))) {
                assertArrayEquals(payload, blobResult.getBlob(0, "blob"));
                assertArrayEquals(payload, blobResult.getBlobByIndex(0, 0));
                assertThrows(TypeMismatchError.class, () -> blobResult.getString(0, "blob"));
            }

            assertEquals(0, session.listExtensions().size());
            assertThrows(LinkrsError.class, () -> session.unloadExtension("missing_extension"));
            assertThrows(LinkrsError.class, () -> session.reloadExtension("missing_extension"));
            assertThrows(LinkrsError.class,
                    () -> session.loadExtension("/nonexistent/linkrs_extension.so"));
            assertThrows(LinkrsError.class,
                    () -> session.installExtension("/nonexistent/linkrs_extension.so"));

            try (BusyHandler handler = new BusyHandler(50)) {
                assertTrue(handler.handle());
                assertTrue(handler.retryCount() >= 1);
                assertTrue(handler.elapsedMs() >= 0);
                assertFalse(handler.isTimeout());
                handler.reset();
                assertEquals(0, handler.retryCount());
            }
            BusyHandler closed = new BusyHandler(50);
            closed.close();
            assertThrows(MisuseError.class, closed::handle);
        }
    }

    @Test
    void errorMapping() {
        try (Session session = db.session()) {
            LinkrsError missing = assertThrows(LinkrsError.class,
                    () -> session.useSpace("no_such_space"));
            assertEquals(10, missing.getCode());
            LinkrsError syntax = assertThrows(LinkrsError.class,
                    () -> session.validateQuery("!!! not a query !!!"));
            assertEquals(1, syntax.getCode());
            assertEquals(1000, syntax.getExtended());
        }
    }

    @Test
    void callbacks() {
        try (Session session = db.session()) {
            java.util.List<String> traced = new java.util.ArrayList<>();
            java.util.concurrent.atomic.AtomicInteger updates = new java.util.concurrent.atomic.AtomicInteger();
            java.util.concurrent.atomic.AtomicBoolean destroyed =
                    new java.util.concurrent.atomic.AtomicBoolean();
            session.setTrace(traced::add);
            session.setUpdateHook((operation, database, table, rowid) -> updates.incrementAndGet());
            session.createFunction("java_add", 2, context -> {
                List<Object> args = context.args();
                return ((Number) args.get(0)).longValue() + ((Number) args.get(1)).longValue();
            }, () -> destroyed.set(true));

            try (Result result = session.execute("RETURN java_add(2, 3) AS value")) {
                assertEquals(5L, result.getInt(0, "value"));
            }

            session.createFunction("java_fail", 0, context -> {
                context.setError("denied by java");
                return null;
            });
            assertThrows(LinkrsError.class,
                    () -> session.execute("RETURN java_fail() AS value"));

            session.deleteFunction("java_add");
            assertTrue(destroyed.get());
            assertThrows(NotFoundError.class, () -> session.deleteFunction("java_add"));
            assertThrows(LinkrsError.class,
                    () -> session.execute("RETURN java_add(1, 2) AS value"));

            try (Transaction txn = session.begin()) {
                try (Result ignored = txn.execute("RETURN 1 AS n")) {
                    // result intentionally closed by try-with-resources
                }
                txn.commit();
            }
            assertFalse(traced.isEmpty());
            session.setTrace(null);
            session.setUpdateHook(null);
        }
    }
}
