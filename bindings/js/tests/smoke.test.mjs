import { describe, it, before, after } from "node:test";
import assert from "node:assert/strict";
import {
  BusyHandler,
  Database,
  FunctionContext,
  LinkrsError,
  MisuseError,
  NotFoundError,
  TypeMismatchError,
} from "../src/index.js";

describe("linkrs js binding smoke", () => {
  let db;

  before(() => {
    db = Database.openMemory();
  });

  after(() => {
    db?.close();
  });

  it("covers schema, session, query and transaction lifecycle", () => {
    assert.ok(Database.libversion());
    assert.equal(db.lastCode, 0);

    db.createSpace("g");
    assert.deepEqual(db.listSpaces(), ["g"]);
    assert.ok(db.getSpace("g"));
    assert.equal(db.getSpace("missing"), null);

    db.createTag("g", "user", [
      { name: "name", data_type: "String", nullable: true, default: null, comment: null },
    ]);
    assert.deepEqual(db.listTags("g"), ["user"]);
    assert.ok(db.getTag("g", "user"));
    db.createEdgeType("g", "knows", [
      { name: "since", data_type: "BigInt", nullable: true, default: null, comment: null },
    ]);
    assert.deepEqual(db.listEdgeTypes("g"), ["knows"]);
    assert.ok(db.getEdgeType("g", "knows"));

    const session = db.session();
    try {
      session.useSpace("g");
      assert.equal(session.currentSpace(), "g");
      assert.equal(session.validateQuery("SHOW SPACES"), true);

      const result = session.execute("SHOW SPACES");
      try {
        assert.ok(result.rowCount() >= 1);
        assert.ok(result.columnNames().length > 0);
        const rows = result.rows();
        assert.equal(rows.length, result.rowCount());
        assert.deepEqual(result.row(0), rows[0]);
      } finally {
        result.close();
      }

      const explained = session.explainQuery("SHOW SPACES");
      try {
        assert.ok(explained.rowCount() >= 0);
      } finally {
        explained.close();
      }

      const stats = session.statistics();
      assert.ok("totalChanges" in stats);

      const txn = session.begin();
      try {
        const inner = txn.execute("SHOW SPACES");
        try {
          assert.ok(inner.rowCount() >= 1);
        } finally {
          inner.close();
        }
        const save = txn.savepoint("sp1");
        txn.rollbackToSavepoint(save);
        txn.releaseSavepoint(save);
      } finally {
        txn.commit();
        txn.close();
      }
      assert.throws(() => txn.commit(), MisuseError);

      const ro = session.beginReadonly();
      try {
        ro.rollback();
      } finally {
        ro.close();
      }
    } finally {
      session.close();
    }

    db.dropEdgeType("g", "knows");
    db.dropTag("g", "user");
    db.dropSpace("g");
    assert.deepEqual(db.listSpaces(), []);
  });

  it("reads typed cells, blobs, extensions and busy handlers", () => {
    const session = db.session();
    try {
      const result = session.execute("RETURN 1 AS n, 1.5 AS f, true AS b, 'hi' AS s");
      try {
        assert.equal(result.cellIsNull(0, 0), false);
        assert.equal(result.getInt(0, "n"), 1n);
        assert.equal(result.getIntByIndex(0, 0), 1n);
        assert.equal(result.getFloat(0, "f"), 1.5);
        assert.equal(result.getFloatByIndex(0, 1), 1.5);
        assert.equal(result.getBool(0, "b"), true);
        assert.equal(result.getBoolByIndex(0, 2), true);
        assert.equal(result.getString(0, "s"), "hi");
        assert.equal(result.getStringByIndex(0, 3), "hi");
        assert.throws(() => result.getInt(0, "s"), TypeMismatchError);
        assert.throws(() => result.getString(0, "n"), TypeMismatchError);
        assert.throws(() => result.cellIsNull(9, 0), MisuseError);
      } finally {
        result.close();
      }

      const nullResult = session.executeParams("RETURN @param_0 AS v", [null]);
      try {
        assert.equal(nullResult.cellIsNull(0, 0), true);
      } finally {
        nullResult.close();
      }

      const payload = Buffer.from([0x00, 0x01, 0xff, 0x62, 0x69, 0x6e]);
      const blobResult = session.executeParams("RETURN @param_0 AS blob", [payload]);
      try {
        assert.deepEqual(blobResult.getBlob(0, "blob"), payload);
        assert.deepEqual(blobResult.getBlobByIndex(0, 0), payload);
        assert.throws(() => blobResult.getString(0, "blob"), TypeMismatchError);
      } finally {
        blobResult.close();
      }

      assert.deepEqual(session.listExtensions(), []);
      assert.throws(() => session.unloadExtension("missing_extension"), LinkrsError);
      assert.throws(() => session.reloadExtension("missing_extension"), LinkrsError);
      assert.throws(() => session.loadExtension("/nonexistent/linkrs_extension.so"), LinkrsError);
      assert.throws(
        () => session.installExtension("/nonexistent/linkrs_extension.so"),
        LinkrsError,
      );

      const handler = new BusyHandler(50);
      try {
        assert.equal(handler.handle(), true);
        assert.ok(handler.retryCount() >= 1);
        assert.ok(handler.elapsedMs() >= 0n);
        assert.equal(handler.isTimeout(), false);
        handler.reset();
        assert.equal(handler.retryCount(), 0);
      } finally {
        handler.close();
      }
      assert.equal(handler.closed, true);
      assert.throws(() => handler.handle(), MisuseError);
    } finally {
      session.close();
    }
  });

  it("supports scalar UDF callbacks, destroy and hooks", () => {
    assert.equal(typeof FunctionContext, "function");
    const session = db.session();
    try {
      const destroyed = [];
      const seenSql = [];
      session.setTrace((sql) => seenSql.push(sql));
      session.createFunction(
        "js_add",
        2,
        (_context, args) => args[0] + args[1],
        () => destroyed.push(true),
      );
      const result = session.execute("RETURN js_add(2, 3) AS value");
      try {
        assert.equal(result.getInt(0, "value"), 5n);
      } finally {
        result.close();
      }
      session.deleteFunction("js_add");
      assert.deepEqual(destroyed, [true]);
      assert.throws(() => session.deleteFunction("js_add"), NotFoundError);
      session.setTrace(null);
      assert.ok(seenSql.length >= 1);
    } finally {
      session.close();
    }
  });

  it("maps errors to typed exceptions", () => {
    const session = db.session();
    try {
      assert.throws(() => session.useSpace("no_such_space"), LinkrsError);
      assert.throws(() => session.validateQuery("!!! not a query !!!"), (err) => {
        assert.ok(err instanceof LinkrsError);
        assert.equal(err.code, 1);
        assert.equal(err.extended, 1000);
        return true;
      });
      assert.ok(db.lastMessage.length >= 0);
    } finally {
      session.close();
    }
  });
});
