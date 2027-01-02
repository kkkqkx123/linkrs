package linkrs

/*
#include <stdlib.h>
#include "bridge.h"
*/
import "C"

import (
	"fmt"
	"sync"
	"sync/atomic"
	"unsafe"
)

// ScalarFunction computes a scalar result from callback arguments. Returning
// an error or calling ctx.SetError surfaces the message to the query engine.
type ScalarFunction func(ctx *FunctionContext, args []any) (any, error)

// AggregateStepFunction accumulates one row for a custom aggregate.
type AggregateStepFunction func(ctx *FunctionContext, args []any) error

// AggregateFinalFunction produces the final aggregate value for a group.
type AggregateFinalFunction func(ctx *FunctionContext) (any, error)

// TraceHook receives each executed SQL statement.
type TraceHook func(sql string)

// CommitHook returns true to veto the commit, matching the non-zero C return.
type CommitHook func() bool

// RollbackHook is called when a transaction rolls back.
type RollbackHook func()

// UpdateHook receives data modification notifications.
type UpdateHook func(operation int, database, table string, rowid int64)

type callbackEntry struct {
	kind     int
	scalar   ScalarFunction
	step     AggregateStepFunction
	final    AggregateFinalFunction
	trace    TraceHook
	commit   CommitHook
	rollback RollbackHook
	update   UpdateHook
	destroy  func()
}

const (
	callbackKindFunction = iota + 1
	callbackKindAggregate
	callbackKindTrace
	callbackKindCommit
	callbackKindRollback
	callbackKindUpdate
)

var (
	callbackTable  sync.Map
	nextCallbackID atomic.Uint64
)

func registerCallback(entry callbackEntry) (uint64, unsafe.Pointer, error) {
	id := nextCallbackID.Add(1)
	ptr := C.linkrsGoHandleNew(C.uint64_t(id))
	if ptr == nil {
		return 0, nil, newError(CodeNoMem, ExtendedNone, -1, "failed to allocate callback handle")
	}
	callbackTable.Store(id, entry)
	return id, ptr, nil
}

func unregisterCallback(id uint64, ptr unsafe.Pointer) {
	if id != 0 {
		callbackTable.Delete(id)
	}
	if ptr != nil {
		C.free(ptr)
	}
}

func releaseHookHandle(ptr unsafe.Pointer) {
	if ptr == nil {
		return
	}
	id := uint64(C.linkrsGoHandleId(ptr))
	unregisterCallback(id, ptr)
}

func lookupCallback(userData unsafe.Pointer) (uint64, callbackEntry, bool) {
	if userData == nil {
		return 0, callbackEntry{}, false
	}
	id := uint64(C.linkrsGoHandleId(userData))
	raw, ok := callbackTable.Load(id)
	if !ok {
		return id, callbackEntry{}, false
	}
	return id, raw.(callbackEntry), true
}

// FunctionContext is passed to UDF callbacks and is only valid while the
// callback is executing.
type FunctionContext struct {
	handle    unsafe.Pointer
	resultSet bool
	errorSet  bool
}

func (c *FunctionContext) ArgCount() int {
	if c == nil || c.handle == nil {
		return 0
	}
	return int(C.linkrs_context_arg_count((*C.struct_linkrs_context_t)(c.handle)))
}

func (c *FunctionContext) ResultType() int {
	if c == nil || c.handle == nil {
		return 0
	}
	return int(C.linkrs_context_result_type((*C.struct_linkrs_context_t)(c.handle)))
}

// UserData returns the opaque callback user data pointer. Go callbacks use an
// internal handle here, so callers should treat the value as opaque.
func (c *FunctionContext) UserData() uintptr {
	if c == nil || c.handle == nil {
		return 0
	}
	return uintptr(C.linkrs_context_user_data((*C.struct_linkrs_context_t)(c.handle)))
}

func (c *FunctionContext) Arg(index int) (any, error) {
	if c == nil || c.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "function context is closed")
	}
	value := C.linkrs_context_get_arg((*C.struct_linkrs_context_t)(c.handle), C.int(index))
	if value == nil {
		return nil, nil
	}
	switch int(C.linkrsGoValueType(value)) {
	case int(C.LINKRS_NULL):
		return nil, nil
	case int(C.LINKRS_BOOL):
		return C.linkrsGoValueBool(value) != 0, nil
	case int(C.LINKRS_INT):
		return int64(C.linkrsGoValueInt(value)), nil
	case int(C.LINKRS_FLOAT):
		return float64(C.linkrsGoValueDouble(value)), nil
	case int(C.LINKRS_STRING):
		length := int(C.linkrsGoValueStringLen(value))
		if length == 0 {
			return "", nil
		}
		data := C.linkrsGoValueStringData(value)
		return C.GoStringN(data, C.int(length)), nil
	case int(C.LINKRS_BLOB):
		length := int(C.linkrsGoValueBlobLen(value))
		if length == 0 {
			return []byte{}, nil
		}
		return C.GoBytes(C.linkrsGoValueBlobData(value), C.int(length)), nil
	default:
		return nil, newError(CodeMisuse, ExtendedNone, -1, "unsupported callback argument value type")
	}
}

func (c *FunctionContext) Args() ([]any, error) {
	count := c.ArgCount()
	args := make([]any, 0, count)
	for i := 0; i < count; i++ {
		value, err := c.Arg(i)
		if err != nil {
			return nil, err
		}
		args = append(args, value)
	}
	return args, nil
}

func (c *FunctionContext) SetResult(value any) error {
	if c == nil || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "function context is closed")
	}
	values, cleanup, err := packOne(value)
	if err != nil {
		return err
	}
	defer cleanup()
	if len(values) == 0 {
		code := C.linkrs_context_set_result((*C.struct_linkrs_context_t)(c.handle), nil)
		if code != C.int(CodeOK) {
			return newError(int(code), ExtendedNone, -1, lastMessage())
		}
		c.resultSet = true
		return nil
	}
	code := C.linkrs_context_set_result((*C.struct_linkrs_context_t)(c.handle), &values[0])
	if code != C.int(CodeOK) {
		return newError(int(code), ExtendedNone, -1, lastMessage())
	}
	c.resultSet = true
	return nil
}

func (c *FunctionContext) SetError(message string) error {
	if c == nil || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "function context is closed")
	}
	cText := cString(message)
	defer C.free(unsafe.Pointer(cText))
	code := C.linkrs_context_set_error((*C.struct_linkrs_context_t)(c.handle), cText)
	if code != C.int(CodeOK) {
		return newError(int(code), ExtendedNone, -1, lastMessage())
	}
	c.errorSet = true
	return nil
}

func contextFromUserData(ctx unsafe.Pointer) uint64 {
	if ctx == nil {
		return 0
	}
	userData := C.linkrs_context_user_data((*C.struct_linkrs_context_t)(ctx))
	if userData == nil {
		return 0
	}
	return uint64(C.linkrsGoHandleId(userData))
}

func reportContextError(ctx unsafe.Pointer, message string) {
	if ctx == nil {
		return
	}
	cText := cString(message)
	defer C.free(unsafe.Pointer(cText))
	C.linkrs_context_set_error((*C.struct_linkrs_context_t)(ctx), cText)
}

// CreateFunction registers a scalar UDF for the session.
func (s *Session) CreateFunction(name string, argc int, fn ScalarFunction, destroy ...func()) error {
	if fn == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "callback must not be nil")
	}
	var onDestroy func()
	if len(destroy) > 0 {
		onDestroy = destroy[0]
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	id, ptr, err := registerCallback(callbackEntry{
		kind:    callbackKindFunction,
		scalar:  fn,
		destroy: onDestroy,
	})
	if err != nil {
		return err
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	code := C.linkrsGoCreateFunction(s.handle, cName, C.int(argc), ptr)
	if code != C.int(CodeOK) {
		unregisterCallback(id, ptr)
		return s.fail(code)
	}
	return nil
}

// CreateAggregate registers an aggregate UDF for the session.
func (s *Session) CreateAggregate(name string, argc int, step AggregateStepFunction,
	final AggregateFinalFunction, destroy ...func()) error {
	if step == nil || final == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "step and final callbacks must not be nil")
	}
	var onDestroy func()
	if len(destroy) > 0 {
		onDestroy = destroy[0]
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	id, ptr, err := registerCallback(callbackEntry{
		kind:    callbackKindAggregate,
		step:    step,
		final:   final,
		destroy: onDestroy,
	})
	if err != nil {
		return err
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	code := C.linkrsGoCreateAggregate(s.handle, cName, C.int(argc), ptr)
	if code != C.int(CodeOK) {
		unregisterCallback(id, ptr)
		return s.fail(code)
	}
	return nil
}

// DeleteFunction unregisters a custom function and invokes its destroy hook.
func (s *Session) DeleteFunction(name string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return s.fail(C.linkrs_delete_function(s.handle, cName))
}

// SetTrace installs or clears (nil) the SQL trace callback.
func (s *Session) SetTrace(hook TraceHook) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var newID uint64
	var newPtr unsafe.Pointer
	oldPtr := s.hookHandles["trace"]
	if hook != nil {
		id, ptr, err := registerCallback(callbackEntry{kind: callbackKindTrace, trace: hook})
		if err != nil {
			return err
		}
		newID, newPtr = id, ptr
	}
	code := C.linkrsGoSetTrace(s.handle, newPtr)
	if code != C.int(CodeOK) {
		unregisterCallback(newID, newPtr)
		return s.fail(code)
	}
	if oldPtr != nil {
		releaseHookHandle(oldPtr)
	}
	if newPtr == nil {
		delete(s.hookHandles, "trace")
	} else {
		s.hookHandles["trace"] = newPtr
	}
	return nil
}

// SetCommitHook installs or clears (nil) the commit hook. The hook returns
// true to veto the commit.
func (s *Session) SetCommitHook(hook CommitHook) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var newPtr unsafe.Pointer
	if hook != nil {
		_, ptr, err := registerCallback(callbackEntry{kind: callbackKindCommit, commit: hook})
		if err != nil {
			return err
		}
		newPtr = ptr
	}
	oldPtr := C.linkrsGoSetCommitHook(s.handle, newPtr)
	if oldPtr != nil {
		releaseHookHandle(oldPtr)
	}
	if newPtr == nil {
		delete(s.hookHandles, "commit")
	} else {
		s.hookHandles["commit"] = newPtr
	}
	return nil
}

// SetRollbackHook installs or clears (nil) the rollback hook.
func (s *Session) SetRollbackHook(hook RollbackHook) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var newPtr unsafe.Pointer
	if hook != nil {
		_, ptr, err := registerCallback(callbackEntry{kind: callbackKindRollback, rollback: hook})
		if err != nil {
			return err
		}
		newPtr = ptr
	}
	oldPtr := C.linkrsGoSetRollbackHook(s.handle, newPtr)
	if oldPtr != nil {
		releaseHookHandle(oldPtr)
	}
	if newPtr == nil {
		delete(s.hookHandles, "rollback")
	} else {
		s.hookHandles["rollback"] = newPtr
	}
	return nil
}

// SetUpdateHook installs or clears (nil) the update hook.
func (s *Session) SetUpdateHook(hook UpdateHook) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var newPtr unsafe.Pointer
	if hook != nil {
		_, ptr, err := registerCallback(callbackEntry{kind: callbackKindUpdate, update: hook})
		if err != nil {
			return err
		}
		newPtr = ptr
	}
	oldPtr := C.linkrsGoSetUpdateHook(s.handle, newPtr)
	if oldPtr != nil {
		releaseHookHandle(oldPtr)
	}
	if newPtr == nil {
		delete(s.hookHandles, "update")
	} else {
		s.hookHandles["update"] = newPtr
	}
	return nil
}

//export goLinkrsScalarCallback
func goLinkrsScalarCallback(ctx unsafe.Pointer) {
	defer func() {
		if recovered := recover(); recovered != nil {
			reportContextError(ctx, fmt.Sprintf("go callback panic: %v", recovered))
		}
	}()
	id := contextFromUserData(ctx)
	raw, ok := callbackTable.Load(id)
	if !ok {
		reportContextError(ctx, "callback entry not found")
		return
	}
	entry := raw.(callbackEntry)
	fc := &FunctionContext{handle: ctx}
	args, err := fc.Args()
	if err != nil {
		_ = fc.SetError(err.Error())
		return
	}
	result, err := entry.scalar(fc, args)
	if err != nil {
		_ = fc.SetError(err.Error())
		return
	}
	if !fc.resultSet && !fc.errorSet {
		if err := fc.SetResult(result); err != nil {
			reportContextError(ctx, err.Error())
		}
	}
}

//export goLinkrsAggregateStepCallback
func goLinkrsAggregateStepCallback(ctx unsafe.Pointer) {
	defer func() {
		if recovered := recover(); recovered != nil {
			reportContextError(ctx, fmt.Sprintf("go aggregate step panic: %v", recovered))
		}
	}()
	id := contextFromUserData(ctx)
	raw, ok := callbackTable.Load(id)
	if !ok {
		reportContextError(ctx, "callback entry not found")
		return
	}
	entry := raw.(callbackEntry)
	fc := &FunctionContext{handle: ctx}
	args, err := fc.Args()
	if err != nil {
		_ = fc.SetError(err.Error())
		return
	}
	if err := entry.step(fc, args); err != nil {
		_ = fc.SetError(err.Error())
	}
}

//export goLinkrsAggregateFinalCallback
func goLinkrsAggregateFinalCallback(ctx unsafe.Pointer) {
	defer func() {
		if recovered := recover(); recovered != nil {
			reportContextError(ctx, fmt.Sprintf("go aggregate final panic: %v", recovered))
		}
	}()
	id := contextFromUserData(ctx)
	raw, ok := callbackTable.Load(id)
	if !ok {
		reportContextError(ctx, "callback entry not found")
		return
	}
	entry := raw.(callbackEntry)
	fc := &FunctionContext{handle: ctx}
	result, err := entry.final(fc)
	if err != nil {
		_ = fc.SetError(err.Error())
		return
	}
	if !fc.resultSet && !fc.errorSet {
		if err := fc.SetResult(result); err != nil {
			reportContextError(ctx, err.Error())
		}
	}
}

//export goLinkrsDestroyCallback
func goLinkrsDestroyCallback(userData unsafe.Pointer) {
	defer func() {
		_ = recover()
	}()
	if userData == nil {
		return
	}
	id := uint64(C.linkrsGoHandleId(userData))
	if raw, ok := callbackTable.LoadAndDelete(id); ok {
		entry := raw.(callbackEntry)
		if entry.destroy != nil {
			entry.destroy()
		}
	}
	C.free(userData)
}

//export goLinkrsTraceCallback
func goLinkrsTraceCallback(sql unsafe.Pointer, userData unsafe.Pointer) {
	defer func() {
		_ = recover()
	}()
	_, entry, ok := lookupCallback(userData)
	if !ok || entry.trace == nil {
		return
	}
	text := ""
	if sql != nil {
		text = C.GoString((*C.char)(sql))
	}
	entry.trace(text)
}

//export goLinkrsCommitCallback
func goLinkrsCommitCallback(userData unsafe.Pointer) C.int {
	defer func() {
		_ = recover()
	}()
	_, entry, ok := lookupCallback(userData)
	if !ok || entry.commit == nil {
		return 0
	}
	if entry.commit() {
		return C.int(1)
	}
	return C.int(0)
}

//export goLinkrsRollbackCallback
func goLinkrsRollbackCallback(userData unsafe.Pointer) {
	defer func() {
		_ = recover()
	}()
	_, entry, ok := lookupCallback(userData)
	if !ok || entry.rollback == nil {
		return
	}
	entry.rollback()
}

//export goLinkrsUpdateCallback
func goLinkrsUpdateCallback(userData unsafe.Pointer, operation C.int,
	database unsafe.Pointer, table unsafe.Pointer, rowid C.int64_t) {
	defer func() {
		_ = recover()
	}()
	_, entry, ok := lookupCallback(userData)
	if !ok || entry.update == nil {
		return
	}
	databaseText := ""
	if database != nil {
		databaseText = C.GoString((*C.char)(database))
	}
	tableText := ""
	if table != nil {
		tableText = C.GoString((*C.char)(table))
	}
	entry.update(int(operation), databaseText, tableText, int64(rowid))
}
