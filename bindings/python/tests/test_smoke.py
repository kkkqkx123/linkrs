"""Smoke coverage for the ctypes binding against a fresh database."""

import unittest

from linkrs import (
    Database,
    LinkrsError,
    MisuseError,
)


class BindingSmokeTest(unittest.TestCase):
    def test_lifecycle(self):
        with Database.open_memory() as db:
            self.assertTrue(db.libversion())
            self.assertEqual(db.errcode, 0)

            db.create_space("g")
            self.assertEqual(db.list_spaces(), ["g"])
            self.assertIsNotNone(db.get_space("g"))
            self.assertIsNone(db.get_space("missing"))

            db.create_tag("g", "user", [
                {"name": "name", "data_type": "String", "nullable": True,
                 "default": None, "comment": None},
            ])
            self.assertEqual(db.list_tags("g"), ["user"])
            self.assertIsNotNone(db.get_tag("g", "user"))
            db.create_edge_type("g", "knows", [
                {"name": "since", "data_type": "BigInt", "nullable": True,
                 "default": None, "comment": None},
            ])
            self.assertEqual(db.list_edge_types("g"), ["knows"])
            self.assertIsNotNone(db.get_edge_type("g", "knows"))

            with db.session() as session:
                session.use_space("g")
                self.assertEqual(session.current_space(), "g")
                self.assertTrue(session.validate_query("SHOW SPACES"))

                with session.execute("SHOW SPACES") as result:
                    self.assertGreaterEqual(result.row_count(), 1)
                    self.assertTrue(result.column_names())
                    rows = result.rows()
                    self.assertEqual(len(rows), result.row_count())
                    self.assertEqual(result.row(0), rows[0])

                with session.explain_query("SHOW SPACES") as explained:
                    self.assertGreaterEqual(explained.row_count(), 0)

                stats = session.statistics()
                self.assertIn("total_changes", stats)

                with session.begin() as txn:
                    with txn.execute("SHOW SPACES") as inner:
                        self.assertGreaterEqual(inner.row_count(), 1)
                    save = txn.savepoint("sp1")
                    txn.rollback_to_savepoint(save)
                    txn.release_savepoint(save)

                with session.begin_readonly() as txn:
                    txn.rollback()

                with session.begin() as txn:
                    txn.commit()
                # Double commit must surface as misuse, not crash.
                with self.assertRaises(MisuseError):
                    txn.commit()

            db.drop_edge_type("g", "knows")
            db.drop_tag("g", "user")
            db.drop_space("g")
            self.assertEqual(db.list_spaces(), [])

        # Use after close must surface as misuse, not crash.
        with self.assertRaises(MisuseError):
            db.session()
        db.close()

    def test_error_mapping(self):
        with Database.open_memory() as db:
            with db.session() as session:
                # Missing space surfaces through the storage layer as IOERR.
                with self.assertRaises(LinkrsError) as ctx:
                    session.use_space("no_such_space")
                self.assertEqual(ctx.exception.code, 10)
                # Garbage text fails validation as a general error with
                # the syntax extended code and a message.
                with self.assertRaises(LinkrsError) as ctx:
                    session.validate_query("!!! not a query !!!")
                self.assertEqual(ctx.exception.code, 1)
                self.assertEqual(ctx.exception.extended, 1000)
                self.assertTrue(db.last_message)
                # The database slot tracks the last executed operation:
                # a failed drop sets it, a later success clears it.
                with self.assertRaises(LinkrsError):
                    db.drop_space("no_such_space")
                self.assertNotEqual(db.errcode, 0)
                db.create_space("tmp")
                self.assertEqual(db.errcode, 0)
                db.drop_space("tmp")
                self.assertEqual(db.errcode, 0)

    def test_cell_accessors_blob_extensions_and_busy_handler(self):
        from linkrs import BusyHandler, TypeMismatchError

        with Database.open_memory() as db:
            with db.session() as session:
                query = "RETURN 1 AS n, 1.5 AS f, true AS b, 'hi' AS s"
                with session.execute(query) as result:
                    self.assertFalse(result.cell_is_null(0, 0))
                    self.assertEqual(result.get_int(0, "n"), 1)
                    self.assertEqual(result.get_int_by_index(0, 0), 1)
                    self.assertAlmostEqual(result.get_float(0, "f"), 1.5)
                    self.assertAlmostEqual(result.get_float_by_index(0, 1), 1.5)
                    self.assertTrue(result.get_bool(0, "b"))
                    self.assertTrue(result.get_bool_by_index(0, 2))
                    self.assertEqual(result.get_string(0, "s"), "hi")
                    self.assertEqual(result.get_string_by_index(0, 3), "hi")
                    with self.assertRaises(TypeMismatchError):
                        result.get_int(0, "s")
                    with self.assertRaises(TypeMismatchError):
                        result.get_string(0, "n")
                    with self.assertRaises(LinkrsError):
                        result.cell_is_null(9, 0)

                with session.execute_params("RETURN @param_0 AS v", [None]) as result:
                    self.assertTrue(result.cell_is_null(0, 0))

                payload = b"\x00\x01\xffbinary"
                with session.execute_params("RETURN @param_0 AS blob", [payload]) as result:
                    self.assertFalse(result.cell_is_null(0, 0))
                    self.assertEqual(result.get_blob(0, "blob"), payload)
                    self.assertEqual(result.get_blob_by_index(0, 0), payload)
                    with self.assertRaises(TypeMismatchError):
                        result.get_string(0, "blob")

                self.assertEqual(session.list_extensions(), [])
                with self.assertRaises(LinkrsError):
                    session.unload_extension("missing_extension")
                with self.assertRaises(LinkrsError):
                    session.reload_extension("missing_extension")
                with self.assertRaises(LinkrsError):
                    session.load_extension("/nonexistent/linkrs_extension.so")
                with self.assertRaises(LinkrsError):
                    session.install_extension("/nonexistent/linkrs_extension.so")

                with BusyHandler(50) as handler:
                    self.assertTrue(handler.handle())
                    self.assertGreaterEqual(handler.retry_count(), 1)
                    self.assertGreaterEqual(handler.elapsed_ms(), 0)
                    self.assertFalse(handler.is_timeout())
                    handler.reset()
                    self.assertEqual(handler.retry_count(), 0)
                self.assertIsNone(handler._handle)
                with self.assertRaises(MisuseError):
                    handler.handle()

    def test_callbacks(self):
        from linkrs import FunctionContext, NotFoundError

        with Database.open_memory() as db:
            with db.session() as session:
                seen_sql = []
                update_events = []
                destroyed = []

                session.set_trace(lambda sql: seen_sql.append(sql))
                session.set_update_hook(
                    lambda op, database, table, rowid: update_events.append(
                        (op, database, table, rowid)
                    )
                )

                def add(context: FunctionContext, args):
                    return args[0] + args[1]

                session.create_function("py_add", 2, add, destroy=lambda: destroyed.append(True))
                with session.execute("RETURN py_add(2, 3) AS value") as result:
                    self.assertEqual(result.get_int(0, "value"), 5)

                def fail(context: FunctionContext, _args):
                    context.set_error("denied by python")

                session.create_function("py_fail", 0, fail)
                with self.assertRaises(LinkrsError):
                    session.execute("RETURN py_fail() AS value")

                aggregate_total = [0]

                def agg_step(_context, args):
                    aggregate_total[0] += args[0]

                def agg_final(_context):
                    return aggregate_total[0]

                session.create_aggregate("py_sum", 1, agg_step, agg_final)
                with session.execute("RETURN py_sum(4) AS total") as result:
                    self.assertEqual(result.get_int(0, "total"), 4)
                session.delete_function("py_sum")

                session.delete_function("py_add")
                self.assertTrue(destroyed)
                with self.assertRaises(NotFoundError):
                    session.delete_function("py_add")
                with self.assertRaises(LinkrsError):
                    session.execute("RETURN py_add(1, 2) AS value")

                with session.begin() as txn:
                    txn.execute("RETURN 1 AS n").close()
                    txn.commit()

                self.assertTrue(seen_sql)
                session.set_trace(None)
                session.set_update_hook(None)
                self.assertFalse(session.closed)


if __name__ == "__main__":
    unittest.main()
