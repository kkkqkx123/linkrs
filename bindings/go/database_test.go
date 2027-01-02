package linkrs

import (
	"bytes"
	"testing"
)

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
}

func TestLifecycle(t *testing.T) {
	if LibVersion() == "" {
		t.Fatal("expected a non-empty library version")
	}
	db, err := OpenMemory()
	must(t, err)
	defer func() { must(t, db.Close()) }()

	if db.LastCode() != CodeOK {
		t.Fatalf("unexpected last code: %d", db.LastCode())
	}

	must(t, db.CreateSpace("g", 1, 1, nil, nil))
	names, err := db.ListSpaces()
	must(t, err)
	if len(names) != 1 || names[0] != "g" {
		t.Fatalf("unexpected space list: %v", names)
	}
	space, err := db.GetSpace("g")
	must(t, err)
	if space == nil {
		t.Fatal("expected space description")
	}
	missing, err := db.GetSpace("missing")
	must(t, err)
	if missing != nil {
		t.Fatalf("expected nil for unknown space, got %v", missing)
	}

	props := []any{map[string]any{
		"name": "name", "data_type": "String",
		"nullable": true, "default": nil, "comment": nil,
	}}
	must(t, db.CreateTag("g", "user", props))
	tags, err := db.ListTags("g")
	must(t, err)
	if len(tags) != 1 || tags[0] != "user" {
		t.Fatalf("unexpected tag list: %v", tags)
	}
	tag, err := db.GetTag("g", "user")
	must(t, err)
	if tag == nil {
		t.Fatal("expected tag description")
	}
	edgeProps := []any{map[string]any{
		"name": "since", "data_type": "BigInt",
		"nullable": true, "default": nil, "comment": nil,
	}}
	must(t, db.CreateEdgeType("g", "knows", edgeProps))
	edges, err := db.ListEdgeTypes("g")
	must(t, err)
	if len(edges) != 1 || edges[0] != "knows" {
		t.Fatalf("unexpected edge type list: %v", edges)
	}

	session, err := db.Session()
	must(t, err)
	defer func() { must(t, session.Close()) }()

	must(t, session.UseSpace("g"))
	current, err := session.CurrentSpace()
	must(t, err)
	if current == nil || *current != "g" {
		t.Fatalf("unexpected current space: %v", current)
	}
	must(t, session.ValidateQuery("SHOW SPACES"))

	result, err := session.Execute("SHOW SPACES")
	must(t, err)
	rows, err := result.Rows()
	must(t, err)
	count, err := result.RowCount()
	must(t, err)
	if len(rows) != count || count < 1 {
		t.Fatalf("unexpected row count: %d vs %d", len(rows), count)
	}
	first, err := result.Row(0)
	must(t, err)
	if len(first) == 0 {
		t.Fatal("expected a non-empty first row")
	}
	columns, err := result.ColumnNames()
	must(t, err)
	if len(columns) == 0 {
		t.Fatal("expected column names")
	}
	must(t, result.Close())

	explained, err := session.ExplainQuery("SHOW SPACES")
	must(t, err)
	must(t, explained.Close())

	stats, err := session.Statistics()
	must(t, err)
	if stats == nil {
		t.Fatal("expected statistics")
	}

	txn, err := session.Begin()
	must(t, err)
	inner, err := txn.Execute("SHOW SPACES")
	must(t, err)
	must(t, inner.Close())
	save, err := txn.Savepoint("sp1")
	must(t, err)
	must(t, txn.RollbackToSavepoint(save))
	must(t, txn.ReleaseSavepoint(save))
	must(t, txn.Commit())
	must(t, txn.Close())
	if err := txn.Commit(); !IsMisuse(err) {
		t.Fatalf("expected misuse on double commit, got %v", err)
	}

	ro, err := session.BeginReadonly()
	must(t, err)
	must(t, ro.Rollback())
	must(t, ro.Close())

	must(t, db.DropEdgeType("g", "knows"))
	must(t, db.DropTag("g", "user"))
	must(t, db.DropSpace("g"))
	names, err = db.ListSpaces()
	must(t, err)
	if len(names) != 0 {
		t.Fatalf("unexpected space list after drop: %v", names)
	}

	if err := session.Close(); err != nil {
		t.Fatalf("second close must succeed: %v", err)
	}
}

func TestErrorMapping(t *testing.T) {
	db, err := OpenMemory()
	must(t, err)
	defer func() { must(t, db.Close()) }()

	session, err := db.Session()
	must(t, err)
	defer func() { must(t, session.Close()) }()

	if err := session.UseSpace("no_such_space"); CodeOf(err) != CodeIO {
		t.Fatalf("expected IO error for missing space, got %v", err)
	}
	if err := session.ValidateQuery("!!! not a query !!!"); CodeOf(err) != CodeError || ExtendedOf(err) != 1000 {
		t.Fatalf("expected general error with syntax extended code, got %v", err)
	}
	if _, err := session.Execute("SHOW SPACES"); err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
}

func TestCellsBlobExtensionsAndBusyHandler(t *testing.T) {
	db, err := OpenMemory()
	must(t, err)
	defer func() { must(t, db.Close()) }()

	session, err := db.Session()
	must(t, err)
	defer func() { must(t, session.Close()) }()

	result, err := session.Execute("RETURN 1 AS n, 1.5 AS f, true AS b, 'hi' AS s")
	must(t, err)
	defer func() { must(t, result.Close()) }()

	flag, err := result.CellIsNull(0, 0)
	must(t, err)
	if flag {
		t.Fatal("expected non-null cell")
	}
	n, err := result.GetInt(0, "n")
	must(t, err)
	if n != 1 {
		t.Fatalf("unexpected int cell: %d", n)
	}
	ni, err := result.GetIntByIndex(0, 0)
	must(t, err)
	if ni != 1 {
		t.Fatalf("unexpected indexed int cell: %d", ni)
	}
	f, err := result.GetFloat(0, "f")
	must(t, err)
	if f != 1.5 {
		t.Fatalf("unexpected float cell: %v", f)
	}
	fi, err := result.GetFloatByIndex(0, 1)
	must(t, err)
	if fi != 1.5 {
		t.Fatalf("unexpected indexed float cell: %v", fi)
	}
	b, err := result.GetBool(0, "b")
	must(t, err)
	if !b {
		t.Fatal("expected true boolean cell")
	}
	bi, err := result.GetBoolByIndex(0, 2)
	must(t, err)
	if !bi {
		t.Fatal("expected indexed true boolean cell")
	}
	s, err := result.GetString(0, "s")
	must(t, err)
	if s != "hi" {
		t.Fatalf("unexpected string cell: %q", s)
	}
	si, err := result.GetStringByIndex(0, 3)
	must(t, err)
	if si != "hi" {
		t.Fatalf("unexpected indexed string cell: %q", si)
	}
	if _, err := result.GetInt(0, "s"); !IsMismatch(err) {
		t.Fatalf("expected mismatch for string cell as int, got %v", err)
	}
	if _, err := result.GetString(0, "n"); !IsMismatch(err) {
		t.Fatalf("expected mismatch for int cell as string, got %v", err)
	}
	if _, err := result.CellIsNull(9, 0); !IsMisuse(err) {
		t.Fatalf("expected misuse for out-of-range cell, got %v", err)
	}

	nullResult, err := session.ExecuteParams("RETURN @param_0 AS v", []any{nil})
	must(t, err)
	isNull, err := nullResult.CellIsNull(0, 0)
	must(t, err)
	if !isNull {
		t.Fatal("expected null cell")
	}
	must(t, nullResult.Close())

	payload := []byte{0x00, 0x01, 0xff, 0x62, 0x69, 0x6e}
	blobResult, err := session.ExecuteParams("RETURN @param_0 AS blob", []any{payload})
	must(t, err)
	blob, err := blobResult.GetBlob(0, "blob")
	must(t, err)
	if !bytes.Equal(blob, payload) {
		t.Fatalf("unexpected blob: %v", blob)
	}
	blobIndex, err := blobResult.GetBlobByIndex(0, 0)
	must(t, err)
	if !bytes.Equal(blobIndex, payload) {
		t.Fatalf("unexpected indexed blob: %v", blobIndex)
	}
	if _, err := blobResult.GetString(0, "blob"); !IsMismatch(err) {
		t.Fatalf("expected mismatch for blob cell as string, got %v", err)
	}
	must(t, blobResult.Close())

	extensions, err := session.ListExtensions()
	must(t, err)
	if len(extensions) != 0 {
		t.Fatalf("expected no extensions, got %v", extensions)
	}
	if err := session.UnloadExtension("missing_extension"); err == nil {
		t.Fatal("expected error unloading missing extension")
	}
	if _, err := session.ReloadExtension("missing_extension"); err == nil {
		t.Fatal("expected error reloading missing extension")
	}
	if err := session.LoadExtension("/nonexistent/linkrs_extension.so"); err == nil {
		t.Fatal("expected error loading missing extension")
	}
	if _, err := session.InstallExtension("/nonexistent/linkrs_extension.so"); err == nil {
		t.Fatal("expected error installing missing extension")
	}

	handler, err := NewBusyHandler(50)
	must(t, err)
	keepWaiting, err := handler.Handle()
	must(t, err)
	if !keepWaiting {
		t.Fatal("expected busy handler to keep waiting")
	}
	retries, err := handler.RetryCount()
	must(t, err)
	if retries < 1 {
		t.Fatalf("unexpected retry count: %d", retries)
	}
	elapsed, err := handler.ElapsedMs()
	must(t, err)
	if elapsed < 0 {
		t.Fatalf("unexpected elapsed time: %d", elapsed)
	}
	timeout, err := handler.IsTimeout()
	must(t, err)
	if timeout {
		t.Fatal("expected timeout not to have expired yet")
	}
	must(t, handler.Reset())
	retries, err = handler.RetryCount()
	must(t, err)
	if retries != 0 {
		t.Fatalf("expected retry count reset to zero, got %d", retries)
	}
	must(t, handler.Close())
	if _, err := handler.Handle(); !IsMisuse(err) {
		t.Fatalf("expected misuse on closed busy handler, got %v", err)
	}
}

func TestCallbacks(t *testing.T) {
	db, err := OpenMemory()
	must(t, err)
	defer func() { must(t, db.Close()) }()
	session, err := db.Session()
	must(t, err)
	defer func() { must(t, session.Close()) }()

	traced := 0
	destroyed := false
	var userData uintptr
	must(t, session.SetTrace(func(_ string) { traced++ }))
	must(t, session.CreateFunction("go_add", 2, func(ctx *FunctionContext, args []any) (any, error) {
		userData = ctx.UserData()
		return args[0].(int64) + args[1].(int64), nil
	}, func() { destroyed = true }))

	result, err := session.Execute("RETURN go_add(2, 3) AS value")
	must(t, err)
	value, err := result.GetInt(0, "value")
	must(t, err)
	if value != 5 {
		t.Fatalf("unexpected callback result: %d", value)
	}
	if userData == 0 {
		t.Fatal("expected non-zero callback user data handle")
	}
	must(t, result.Close())

	must(t, session.CreateFunction("go_fail", 0, func(_ *FunctionContext, _ []any) (any, error) {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "denied by go")
	}))
	if _, err := session.Execute("RETURN go_fail() AS value"); err == nil {
		t.Fatal("expected callback error")
	}

	aggregateTotal := int64(0)
	must(t, session.CreateAggregate("go_sum", 1,
		func(_ *FunctionContext, args []any) error {
			aggregateTotal += args[0].(int64)
			return nil
		},
		func(_ *FunctionContext) (any, error) {
			return aggregateTotal, nil
		}))
	aggregateResult, err := session.Execute("RETURN go_sum(4) AS total")
	must(t, err)
	aggregateValue, err := aggregateResult.GetInt(0, "total")
	must(t, err)
	if aggregateValue != 4 {
		t.Fatalf("unexpected aggregate callback result: %d", aggregateValue)
	}
	must(t, aggregateResult.Close())
	must(t, session.DeleteFunction("go_sum"))

	must(t, session.DeleteFunction("go_add"))
	if !destroyed {
		t.Fatal("expected destroy callback")
	}
	if err := session.DeleteFunction("go_add"); !IsNotFound(err) {
		t.Fatalf("expected not found after delete, got %v", err)
	}
	if _, err := session.Execute("RETURN go_add(1, 2) AS value"); err == nil {
		t.Fatal("expected deleted function to fail")
	}
	if traced == 0 {
		t.Fatal("expected trace callback to fire")
	}
	must(t, session.SetTrace(nil))
	must(t, session.SetUpdateHook(func(_ int, _, _ string, _ int64) {}))
	must(t, session.SetUpdateHook(nil))
	must(t, session.SetCommitHook(func() bool { return false }))
	must(t, session.SetCommitHook(nil))
	must(t, session.SetRollbackHook(func() {}))
	must(t, session.SetRollbackHook(nil))
}
