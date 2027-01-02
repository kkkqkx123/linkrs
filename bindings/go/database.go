package linkrs

/*
#cgo CFLAGS: -I${SRCDIR} -I${SRCDIR}/../../include
#cgo LDFLAGS: -L${SRCDIR}/../../target/debug -L${SRCDIR}/../../target/release -llinkrs -Wl,-rpath,${SRCDIR}/../../target/debug -Wl,-rpath,${SRCDIR}/../../target/release
#include <stdlib.h>
#include "linkrs.h"
#include "bridge.h"
*/
import "C"

import (
	"encoding/json"
	"runtime"
	"sort"
	"sync"
	"unsafe"
)

// Statistics mirrors linkrs_session_statistics_t.
type Statistics struct {
	LastChanges        uint64 `json:"last_changes"`
	TotalChanges       uint64 `json:"total_changes"`
	LastInsertVertexID uint64 `json:"last_insert_vertex_id"`
	LastInsertEdgeID   uint64 `json:"last_insert_edge_id"`
}

// MigrationReport mirrors linkrs_migration_report_t in decoded form.
type MigrationReport struct {
	Success        bool   `json:"success"`
	StepsCompleted uint64 `json:"steps_completed"`
	RowsMigrated   uint64 `json:"rows_migrated"`
	Errors         []any  `json:"errors"`
}

// lastMessage drains the thread-local error text into a Go string.
func lastMessage() string {
	buf := make([]byte, 4096)
	n := C.linkrs_errmsg((*C.char)(unsafe.Pointer(&buf[0])), C.uintptr_t(len(buf)))
	if n <= 0 {
		return ""
	}
	if int(n) > len(buf) {
		n = C.int32_t(len(buf))
	}
	return string(buf[:n])
}

func takeString(out *C.char) string {
	if out == nil {
		return ""
	}
	text := C.GoString(out)
	C.linkrs_free_string(out)
	return text
}

func decodeText(out *C.char, target any) error {
	text := takeString(out)
	if err := json.Unmarshal([]byte(text), target); err != nil {
		return newError(CodeInternal, ExtendedNone, -1, "failed to decode engine response")
	}
	return nil
}

func cString(text string) *C.char {
	return C.CString(text)
}

func nullableString(text *string) *C.char {
	if text == nil {
		return nil
	}
	return C.CString(*text)
}

func strPtr(text string) *string { return &text }

// packValues builds a C array of linkrs_value_t scalars. Only nil, bool,
// int/int64, float64, string and []byte are accepted. []byte copies its
// bytes into a C allocation and tags the value as a binary blob. Returned
// free functions release the C copies; call them after the FFI call returns.
func packValues(params []any) ([]C.struct_linkrs_value_t, []func(), error) {
	values := make([]C.struct_linkrs_value_t, len(params))
	var frees []func()
	for i, item := range params {
		switch v := item.(type) {
		case nil:
			values[i].type_ = C.LINKRS_NULL
		case bool:
			values[i].type_ = C.LINKRS_BOOL
			if v {
				*(*C.bool)(unsafe.Pointer(&values[i].data)) = true
			}
		case int:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case int8:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case int16:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case int32:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case int64:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case uint:
			if uint64(v) > uint64(^uint64(0)>>1) {
				for _, free := range frees {
					free()
				}
				return nil, nil, newError(CodeMisuse, ExtendedNone, -1, "integer parameter exceeds int64 range")
			}
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case uint8:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case uint16:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case uint32:
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case uint64:
			if v > uint64(^uint64(0)>>1) {
				for _, free := range frees {
					free()
				}
				return nil, nil, newError(CodeMisuse, ExtendedNone, -1, "integer parameter exceeds int64 range")
			}
			values[i].type_ = C.LINKRS_INT
			*(*C.int64_t)(unsafe.Pointer(&values[i].data)) = C.int64_t(v)
		case float32:
			values[i].type_ = C.LINKRS_FLOAT
			*(*C.double)(unsafe.Pointer(&values[i].data)) = C.double(v)
		case float64:
			values[i].type_ = C.LINKRS_FLOAT
			*(*C.double)(unsafe.Pointer(&values[i].data)) = C.double(v)
		case string:
			raw := C.CString(v)
			frees = append(frees, func() { C.free(unsafe.Pointer(raw)) })
			values[i].type_ = C.LINKRS_STRING
			str := (*C.struct_linkrs_string_t)(unsafe.Pointer(&values[i].data))
			str.data = raw
			str.len = C.uintptr_t(len(v))
		case []byte:
			raw := C.CBytes(v)
			frees = append(frees, func() { C.free(raw) })
			values[i].type_ = C.LINKRS_BLOB
			blob := (*C.struct_linkrs_blob_t)(unsafe.Pointer(&values[i].data))
			blob.data = (*C.uint8_t)(raw)
			blob.len = C.uintptr_t(len(v))
		default:
			for _, free := range frees {
				free()
			}
			return nil, nil, newError(CodeMisuse, ExtendedNone, -1, "unsupported query parameter type")
		}
	}
	done := func() {
		for _, free := range frees {
			free()
		}
	}
	return values, []func(){done}, nil
}

// packOne builds a one-element scalar value array.
func packOne(value any) ([]C.struct_linkrs_value_t, func(), error) {
	values, dones, err := packValues([]any{value})
	if err != nil {
		return nil, nil, err
	}
	return values, dones[0], nil
}

func jsonArrayArg(value any) (string, error) {
	if value == nil {
		return "[]", nil
	}
	return jsonText(value)
}

func valueParts(values []C.struct_linkrs_value_t) (*C.struct_linkrs_value_t, C.size_t) {
	if len(values) == 0 {
		return nil, 0
	}
	return &values[0], C.size_t(len(values))
}

func namesPtr(names []*C.char) **C.char {
	if len(names) == 0 {
		return nil
	}
	return &names[0]
}

// packNamed builds sorted name pointers and their scalar values. The returned
// cleanup releases every CString copy.
func packNamed(params map[string]any) ([]*C.char, []C.struct_linkrs_value_t, func(), error) {
	keys := make([]string, 0, len(params))
	for key := range params {
		keys = append(keys, key)
	}
	sort.Strings(keys)
	ordered := make([]any, len(keys))
	for i, key := range keys {
		ordered[i] = params[key]
	}
	values, dones, err := packValues(ordered)
	if err != nil {
		return nil, nil, nil, err
	}
	frees := make([]func(), 0, len(keys)+len(dones))
	frees = append(frees, dones...)
	names := make([]*C.char, len(keys))
	for i, key := range keys {
		cKey := C.CString(key)
		names[i] = cKey
		keyCopy := cKey
		frees = append(frees, func() { C.free(unsafe.Pointer(keyCopy)) })
	}
	cleanup := func() {
		for _, free := range frees {
			free()
		}
	}
	return names, values, cleanup, nil
}

func jsonText(value any) (string, error) {
	if text, ok := value.(string); ok {
		return text, nil
	}
	raw, err := json.Marshal(value)
	if err != nil {
		return "", newError(CodeMisuse, ExtendedNone, -1, "value is not JSON serializable")
	}
	return string(raw), nil
}

func flagCode(flag bool) C.int {
	if flag {
		return 1
	}
	return 0
}

// Config owns one native configuration handle.
type Config struct {
	mu     sync.RWMutex
	handle *C.struct_linkrs_config_t
	closed bool
}

func newConfig(handle *C.struct_linkrs_config_t) (*Config, error) {
	if handle == nil {
		return nil, newError(CodeNoMem, ExtendedNone, -1, lastMessage())
	}
	cfg := &Config{handle: handle}
	runtime.SetFinalizer(cfg, func(target *Config) { _ = target.Close() })
	return cfg, nil
}

// NewConfig creates a default configuration.
func NewConfig() (*Config, error) {
	return newConfig(C.linkrs_config_new())
}

// ConfigForFile loads a configuration from a file.
func ConfigForFile(path string) (*Config, error) {
	cPath := cString(path)
	defer C.free(unsafe.Pointer(cPath))
	return newConfig(C.linkrs_config_file(cPath))
}

// MemoryConfig creates an in-memory configuration.
func MemoryConfig() (*Config, error) {
	return newConfig(C.linkrs_config_memory())
}

// Close releases the configuration handle. Safe to call more than once.
func (c *Config) Close() error {
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.closed {
		return nil
	}
	c.closed = true
	handle := c.handle
	c.handle = nil
	if handle != nil {
		if code := C.linkrs_config_free(handle); code != C.int(CodeOK) {
			return newError(int(code), ExtendedNone, -1, lastMessage())
		}
	}
	return nil
}

// Closed reports whether the configuration has been closed.
func (c *Config) Closed() bool {
	c.mu.RLock()
	defer c.mu.RUnlock()
	return c.closed
}

func (c *Config) fail(code C.int) error {
	if code == C.int(CodeOK) {
		return nil
	}
	return newError(int(code), ExtendedNone, -1, lastMessage())
}

// SetCacheSize sets the cache size in megabytes.
func (c *Config) SetCacheSize(sizeMb int) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_cache_size(c.handle, C.int(sizeMb)))
}

// SetTimeout sets the default timeout in milliseconds.
func (c *Config) SetTimeout(timeoutMs int) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_timeout(c.handle, C.int(timeoutMs)))
}

// SetReadOnly toggles read-only opening.
func (c *Config) SetReadOnly(readOnly bool) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_read_only(c.handle, flagCode(readOnly)))
}

// SetCreateIfMissing toggles creating the database when the path is absent.
func (c *Config) SetCreateIfMissing(create bool) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_create_if_missing(c.handle, flagCode(create)))
}

// SetEnableWAL toggles write-ahead logging.
func (c *Config) SetEnableWAL(enable bool) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_enable_wal(c.handle, flagCode(enable)))
}

// SetCheckpointOnClose toggles a final checkpoint on close.
func (c *Config) SetCheckpointOnClose(enable bool) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_checkpoint_on_close(c.handle, flagCode(enable)))
}

// SetSyncMode selects 0=Full, 1=Normal, 2=Off.
func (c *Config) SetSyncMode(mode int) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_sync_mode(c.handle, C.int(mode)))
}

// SetVectorEnabled toggles the vector subsystem.
func (c *Config) SetVectorEnabled(enable bool) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	return c.fail(C.linkrs_config_set_vector_enabled(c.handle, flagCode(enable)))
}

// SetVectorLocalDir selects the local vector engine directory.
func (c *Config) SetVectorLocalDir(directory string) error {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	cDir := cString(directory)
	defer C.free(unsafe.Pointer(cDir))
	return c.fail(C.linkrs_config_set_vector_local_dir(c.handle, cDir))
}

// SetVectorQdrant configures the remote Qdrant engine from a JSON document.
func (c *Config) SetVectorQdrant(client any) error {
	text, err := jsonText(client)
	if err != nil {
		return err
	}
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	cClient := cString(text)
	defer C.free(unsafe.Pointer(cClient))
	return c.fail(C.linkrs_config_set_vector_qdrant(c.handle, cClient))
}

// IsMemory reports whether the configuration targets an in-memory database.
func (c *Config) IsMemory() (bool, error) {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	flag := int(C.linkrs_config_is_memory(c.handle))
	if flag < 0 {
		return false, newError(CodeMisuse, ExtendedNone, -1, lastMessage())
	}
	return flag != 0, nil
}

// GetPath returns the configured database path, or nil for memory configs.
func (c *Config) GetPath() (*string, error) {
	c.mu.RLock()
	defer c.mu.RUnlock()
	if c.closed || c.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	out := C.linkrs_config_get_path(c.handle)
	if out == nil {
		return nil, nil
	}
	return strPtr(takeString(out)), nil
}

// Database owns one native database handle.
type Database struct {
	mu     sync.RWMutex
	handle *C.struct_linkrs_t
	closed bool
}

func trackDatabase(handle *C.struct_linkrs_t) *Database {
	db := &Database{handle: handle}
	runtime.SetFinalizer(db, func(target *Database) { _ = target.Close() })
	return db
}

// Open opens the database at path.
func Open(path string) (*Database, error) {
	cPath := cString(path)
	defer C.free(unsafe.Pointer(cPath))
	var out *C.struct_linkrs_t
	if code := C.linkrs_open(cPath, &out); code != C.int(CodeOK) {
		return nil, newError(int(code), ExtendedNone, -1, lastMessage())
	}
	return trackDatabase(out), nil
}

// OpenMemory opens an in-memory database.
func OpenMemory() (*Database, error) {
	var out *C.struct_linkrs_t
	if code := C.linkrs_open_memory(&out); code != C.int(CodeOK) {
		return nil, newError(int(code), ExtendedNone, -1, lastMessage())
	}
	return trackDatabase(out), nil
}

// OpenWithConfig opens the database described by cfg. The config stays
// usable and must still be closed by the caller.
func OpenWithConfig(cfg *Config) (*Database, error) {
	cfg.mu.RLock()
	defer cfg.mu.RUnlock()
	if cfg.closed || cfg.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "config is closed")
	}
	var out *C.struct_linkrs_t
	if code := C.linkrs_open_with_config(cfg.handle, &out); code != C.int(CodeOK) {
		return nil, newError(int(code), ExtendedNone, -1, lastMessage())
	}
	return trackDatabase(out), nil
}

// Close releases the database handle. Safe to call more than once.
func (db *Database) Close() error {
	db.mu.Lock()
	defer db.mu.Unlock()
	if db.closed {
		return nil
	}
	db.closed = true
	handle := db.handle
	db.handle = nil
	if handle != nil {
		if code := C.linkrs_close(handle); code != C.int(CodeOK) {
			return newError(int(code), ExtendedNone, -1, lastMessage())
		}
	}
	return nil
}

// Closed reports whether the database has been closed.
func (db *Database) Closed() bool {
	db.mu.RLock()
	defer db.mu.RUnlock()
	return db.closed
}

// LastCode reports the database-level status code.
func (db *Database) LastCode() int {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return CodeMisuse
	}
	return int(C.linkrs_errcode(db.handle))
}

// LastMessage drains the thread-local error text without raising.
func (db *Database) LastMessage() string {
	return lastMessage()
}

// LibVersion returns the library version string.
func LibVersion() string {
	return C.GoString(C.linkrs_libversion())
}

// Session opens a new session on the database.
func (db *Database) Session() (*Session, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	var out *C.struct_linkrs_session_t
	if code := C.linkrs_session_create(db.handle, &out); code != C.int(CodeOK) {
		return nil, newError(int(code), ExtendedNone, -1, lastMessage())
	}
	session := &Session{
		handle:      out,
		db:          db,
		hookHandles: make(map[string]unsafe.Pointer),
	}
	runtime.SetFinalizer(session, func(target *Session) { _ = target.Close() })
	return session, nil
}

func (db *Database) fail(code C.int) error {
	if code == C.int(CodeOK) {
		return nil
	}
	return newError(int(code), ExtendedNone, -1, lastMessage())
}

// CreateSpace creates a graph space. Nil vidType/comment select defaults.
func (db *Database) CreateSpace(name string, partitions, replicas int, vidType, comment *string) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	cVid := nullableString(vidType)
	if cVid != nil {
		defer C.free(unsafe.Pointer(cVid))
	}
	cComment := nullableString(comment)
	if cComment != nil {
		defer C.free(unsafe.Pointer(cComment))
	}
	return db.fail(C.linkrs_create_space(db.handle, cName, C.int(partitions), C.int(replicas), cVid, cComment))
}

// DropSpace drops a graph space by name.
func (db *Database) DropSpace(name string) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return db.fail(C.linkrs_drop_space(db.handle, cName))
}

// ListSpaces lists graph space names.
func (db *Database) ListSpaces() ([]string, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	out := C.linkrs_list_spaces(db.handle)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var names []string
	if err := decodeText(out, &names); err != nil {
		return nil, err
	}
	if names == nil {
		names = []string{}
	}
	return names, nil
}

// GetSpace describes a graph space, or returns nil when unknown.
func (db *Database) GetSpace(name string) (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	out := C.linkrs_get_space(db.handle, cName)
	if out == nil {
		return nil, nil
	}
	var space map[string]any
	if err := decodeText(out, &space); err != nil {
		return nil, err
	}
	return space, nil
}

// CreateTag creates a tag in a space. A nil properties list stores no fields.
func (db *Database) CreateTag(space, name string, properties any) error {
	return db.tagOrEdgeType(true, space, name, properties)
}

// DropTag drops a tag from a space.
func (db *Database) DropTag(space, name string) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return db.fail(C.linkrs_drop_tag(db.handle, cSpace, cName))
}

// ListTags lists tag names in a space.
func (db *Database) ListTags(space string) ([]string, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	out := C.linkrs_list_tags(db.handle, cSpace)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var names []string
	if err := decodeText(out, &names); err != nil {
		return nil, err
	}
	if names == nil {
		names = []string{}
	}
	return names, nil
}

// GetTag describes a tag, or returns nil when unknown.
func (db *Database) GetTag(space, name string) (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	out := C.linkrs_get_tag(db.handle, cSpace, cName)
	if out == nil {
		return nil, nil
	}
	var tag map[string]any
	if err := decodeText(out, &tag); err != nil {
		return nil, err
	}
	return tag, nil
}

// CreateEdgeType creates an edge type in a space.
func (db *Database) CreateEdgeType(space, name string, properties any) error {
	return db.tagOrEdgeType(false, space, name, properties)
}

// DropEdgeType drops an edge type from a space.
func (db *Database) DropEdgeType(space, name string) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return db.fail(C.linkrs_drop_edge_type(db.handle, cSpace, cName))
}

// ListEdgeTypes lists edge type names in a space.
func (db *Database) ListEdgeTypes(space string) ([]string, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	out := C.linkrs_list_edge_types(db.handle, cSpace)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var names []string
	if err := decodeText(out, &names); err != nil {
		return nil, err
	}
	if names == nil {
		names = []string{}
	}
	return names, nil
}

// GetEdgeType describes an edge type, or returns nil when unknown.
func (db *Database) GetEdgeType(space, name string) (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	out := C.linkrs_get_edge_type(db.handle, cSpace, cName)
	if out == nil {
		return nil, nil
	}
	var edge map[string]any
	if err := decodeText(out, &edge); err != nil {
		return nil, err
	}
	return edge, nil
}

func (db *Database) tagOrEdgeType(isTag bool, space, name string, properties any) error {
	var raw []byte
	var present bool
	if properties != nil {
		body, err := json.Marshal(properties)
		if err != nil {
			return newError(CodeMisuse, ExtendedNone, -1, "properties are not JSON serializable")
		}
		raw, present = body, true
	}
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	var cProps *C.char
	if present {
		cProps = C.CString(string(raw))
		defer C.free(unsafe.Pointer(cProps))
	}
	if isTag {
		return db.fail(C.linkrs_create_tag(db.handle, cSpace, cName, cProps))
	}
	return db.fail(C.linkrs_create_edge_type(db.handle, cSpace, cName, cProps))
}

// GetConfigValue reads one runtime section.key value, or nil when unknown.
func (db *Database) GetConfigValue(section, key string) (*string, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSection := cString(section)
	defer C.free(unsafe.Pointer(cSection))
	cKey := cString(key)
	defer C.free(unsafe.Pointer(cKey))
	out := C.linkrs_config_get_value(db.handle, cSection, cKey)
	if out == nil {
		return nil, nil
	}
	return strPtr(takeString(out)), nil
}

// UpdateConfigValue writes one runtime section.key value.
func (db *Database) UpdateConfigValue(section, key, value string) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSection := cString(section)
	defer C.free(unsafe.Pointer(cSection))
	cKey := cString(key)
	defer C.free(unsafe.Pointer(cKey))
	cValue := cString(value)
	defer C.free(unsafe.Pointer(cValue))
	return db.fail(C.linkrs_config_update_value(db.handle, cSection, cKey, cValue))
}

// ResetConfigValue resets one runtime section.key to its compiled default.
func (db *Database) ResetConfigValue(section, key string) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSection := cString(section)
	defer C.free(unsafe.Pointer(cSection))
	cKey := cString(key)
	defer C.free(unsafe.Pointer(cKey))
	return db.fail(C.linkrs_config_reset_value(db.handle, cSection, cKey))
}

// BulkUpdateConfig applies a JSON object or Go value mapping
// "section.key" to its value string.
func (db *Database) BulkUpdateConfig(updates any) error {
	text, err := jsonText(updates)
	if err != nil {
		return err
	}
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cUpdates := cString(text)
	defer C.free(unsafe.Pointer(cUpdates))
	return db.fail(C.linkrs_config_bulk_update(db.handle, cUpdates))
}

// Overview returns the database overview document.
func (db *Database) Overview() (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	out := C.linkrs_database_overview(db.handle)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var overview map[string]any
	if err := decodeText(out, &overview); err != nil {
		return nil, err
	}
	return overview, nil
}

// ExportToFile runs query and writes CSV (0) or JSONL (1) to path,
// returning the number of rows written.
func (db *Database) ExportToFile(query, path string, format int) (uint64, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	cPath := cString(path)
	defer C.free(unsafe.Pointer(cPath))
	var rows C.uint64_t
	if err := db.fail(C.linkrs_export_to_file(db.handle, cQuery, cPath, C.int(format), &rows)); err != nil {
		return 0, err
	}
	return uint64(rows), nil
}

// KillTransaction terminates another transaction by id.
func (db *Database) KillTransaction(id uint64) error {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	return db.fail(C.linkrs_kill_transaction(db.handle, C.uint64_t(id)))
}

// TransactionCount returns the number of active transactions.
func (db *Database) TransactionCount() (int, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	count := int(C.linkrs_transaction_count(db.handle))
	if count < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return count, nil
}

// TransactionList returns the active transactions.
func (db *Database) TransactionList() ([]map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	out := C.linkrs_transaction_list(db.handle)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var list []map[string]any
	if err := decodeText(out, &list); err != nil {
		return nil, err
	}
	if list == nil {
		list = []map[string]any{}
	}
	return list, nil
}

// TransactionMetrics returns the transaction metrics document.
func (db *Database) TransactionMetrics() (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	out := C.linkrs_transaction_metrics(db.handle)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var metrics map[string]any
	if err := decodeText(out, &metrics); err != nil {
		return nil, err
	}
	return metrics, nil
}

// LabelVersionHistory returns the label version history, or nil when unknown.
func (db *Database) LabelVersionHistory(space, label string, isEdge bool) (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cLabel := cString(label)
	defer C.free(unsafe.Pointer(cLabel))
	out := C.linkrs_label_version_history(db.handle, cSpace, cLabel, flagCode(isEdge))
	if out == nil {
		return nil, nil
	}
	var history map[string]any
	if err := decodeText(out, &history); err != nil {
		return nil, err
	}
	return history, nil
}

// AppliedVersions returns the schema versions applied to a label.
func (db *Database) AppliedVersions(space, label string, isEdge bool) ([]uint64, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cLabel := cString(label)
	defer C.free(unsafe.Pointer(cLabel))
	out := C.linkrs_applied_versions(db.handle, cSpace, cLabel, flagCode(isEdge))
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var versions []uint64
	if err := decodeText(out, &versions); err != nil {
		return nil, err
	}
	if versions == nil {
		versions = []uint64{}
	}
	return versions, nil
}

// MigrationPlan generates a migration plan for a label.
func (db *Database) MigrationPlan(space, label string, isEdge bool, fromVersion, toVersion uint64, expandContract bool) (map[string]any, error) {
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cSpace := cString(space)
	defer C.free(unsafe.Pointer(cSpace))
	cLabel := cString(label)
	defer C.free(unsafe.Pointer(cLabel))
	out := C.linkrs_migration_plan_json(db.handle, cSpace, cLabel, flagCode(isEdge),
		C.uint64_t(fromVersion), C.uint64_t(toVersion), flagCode(expandContract))
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var plan map[string]any
	if err := decodeText(out, &plan); err != nil {
		return nil, err
	}
	return plan, nil
}

func (db *Database) migrate(plan any, rollback bool) (*MigrationReport, error) {
	text, err := jsonText(plan)
	if err != nil {
		return nil, err
	}
	db.mu.RLock()
	defer db.mu.RUnlock()
	if db.closed || db.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "database is closed")
	}
	cPlan := cString(text)
	defer C.free(unsafe.Pointer(cPlan))
	var report *C.struct_linkrs_migration_report_t
	if rollback {
		report = C.linkrs_migration_rollback(db.handle, cPlan)
	} else {
		report = C.linkrs_migration_execute(db.handle, cPlan)
	}
	if report == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	success := report.success != 0
	steps := uint64(report.steps_completed)
	rows := uint64(report.rows_migrated)
	errorsText := "[]"
	if report.errors_json != nil {
		errorsText = C.GoString(report.errors_json)
	}
	C.linkrs_migration_report_free(report)
	var errorsList []any
	if err := json.Unmarshal([]byte(errorsText), &errorsList); err != nil {
		return nil, newError(CodeInternal, ExtendedNone, -1, "failed to decode migration report errors")
	}
	if errorsList == nil {
		errorsList = []any{}
	}
	return &MigrationReport{
		Success:        success,
		StepsCompleted: steps,
		RowsMigrated:   rows,
		Errors:         errorsList,
	}, nil
}

// MigrationExecute runs a migration plan (JSON string or Go value).
func (db *Database) MigrationExecute(plan any) (*MigrationReport, error) {
	return db.migrate(plan, false)
}

// MigrationRollback rolls back a migration plan (JSON string or Go value).
func (db *Database) MigrationRollback(plan any) (*MigrationReport, error) {
	return db.migrate(plan, true)
}

// Session owns one native session handle and keeps its database alive.
type Session struct {
	mu          sync.RWMutex
	handle      *C.struct_linkrs_session_t
	db          *Database
	closed      bool
	hookHandles map[string]unsafe.Pointer
}

// Close releases the session handle. Safe to call more than once.
func (s *Session) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return nil
	}
	s.closed = true
	handle := s.handle
	s.handle = nil
	var closeErr error
	if handle != nil {
		if code := C.linkrs_session_close(handle); code != C.int(CodeOK) {
			closeErr = newError(int(code), ExtendedNone, -1, lastMessage())
		}
	}
	for _, ptr := range s.hookHandles {
		releaseHookHandle(ptr)
	}
	s.hookHandles = make(map[string]unsafe.Pointer)
	return closeErr
}

// Closed reports whether the session has been closed.
func (s *Session) Closed() bool {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.closed
}

func (s *Session) fail(code C.int) error {
	if code == C.int(CodeOK) {
		return nil
	}
	var extended, offset int
	if s.handle != nil {
		extended = int(C.linkrs_extended_errcode(s.handle))
		offset = int(C.linkrs_error_offset(s.handle))
	}
	return newError(int(code), extended, offset, lastMessage())
}

// UseSpace switches the session to a graph space.
func (s *Session) UseSpace(name string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return s.fail(C.linkrs_session_use_space(s.handle, cName))
}

// CurrentSpace returns the current graph space name, or nil when unset.
func (s *Session) CurrentSpace() (*string, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	out := C.linkrs_session_current_space(s.handle)
	if out == nil {
		return nil, nil
	}
	return strPtr(takeString(out)), nil
}

// Execute runs a query and returns its result set.
func (s *Session) Execute(query string) (*Result, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := s.fail(C.linkrs_execute(s.handle, cQuery, &out)); err != nil {
		return nil, err
	}
	return newResult(out, s), nil
}

// ExecuteParams runs a parameterized query. Params accept nil, bool,
// int/int64, float64 and string.
func (s *Session) ExecuteParams(query string, params []any) (*Result, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	if len(params) == 0 {
		cQuery := cString(query)
		defer C.free(unsafe.Pointer(cQuery))
		var out *C.struct_linkrs_result_t
		if err := s.fail(C.linkrs_execute(s.handle, cQuery, &out)); err != nil {
			return nil, err
		}
		return newResult(out, s), nil
	}
	values, done, err := packValues(params)
	if err != nil {
		return nil, err
	}
	defer done[0]()
	data, size := valueParts(values)
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := s.fail(C.linkrs_execute_params(s.handle, cQuery, data, size, &out)); err != nil {
		return nil, err
	}
	return newResult(out, s), nil
}

// ValidateQuery checks a query without running it.
func (s *Session) ValidateQuery(query string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	return s.fail(C.linkrs_validate_query(s.handle, cQuery))
}

// ExplainQuery explains a query without running it.
func (s *Session) ExplainQuery(query string) (*Result, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := s.fail(C.linkrs_explain_query(s.handle, cQuery, &out)); err != nil {
		return nil, err
	}
	return newResult(out, s), nil
}

// Statistics returns the session statistics snapshot.
func (s *Session) Statistics() (*Statistics, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var raw C.struct_linkrs_session_statistics_t
	if err := s.fail(C.linkrs_session_get_statistics(s.handle, &raw)); err != nil {
		return nil, err
	}
	return &Statistics{
		LastChanges:        uint64(raw.last_changes),
		TotalChanges:       uint64(raw.total_changes),
		LastInsertVertexID: uint64(raw.last_insert_vertex_id),
		LastInsertEdgeID:   uint64(raw.last_insert_edge_id),
	}, nil
}

// Begin starts a transaction on the session.
func (s *Session) Begin() (*Transaction, error) {
	return s.begin(false)
}

// BeginReadonly starts a read-only transaction on the session.
func (s *Session) BeginReadonly() (*Transaction, error) {
	return s.begin(true)
}

func (s *Session) begin(readonly bool) (*Transaction, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var out *C.struct_linkrs_txn_t
	var code C.int
	if readonly {
		code = C.linkrs_txn_begin_readonly(s.handle, &out)
	} else {
		code = C.linkrs_txn_begin(s.handle, &out)
	}
	if err := s.fail(code); err != nil {
		return nil, err
	}
	txn := &Transaction{handle: out, session: s}
	runtime.SetFinalizer(txn, func(target *Transaction) { _ = target.Close() })
	return txn, nil
}

// BeginWithConfig starts a transaction from a JSON config object, string, or
// nil for defaults. Recognized keys: read_only, timeout_ms,
// query_timeout_ms, statement_timeout_ms, idle_timeout_ms, durability,
// isolation.
func (s *Session) BeginWithConfig(config any) (*Transaction, error) {
	var text string
	var hasText bool
	switch v := config.(type) {
	case nil:
		hasText = false
	case string:
		text, hasText = v, true
	default:
		body, err := json.Marshal(v)
		if err != nil {
			return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction config is not JSON serializable")
		}
		text, hasText = string(body), true
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var cConfig *C.char
	if hasText {
		cConfig = cString(text)
		defer C.free(unsafe.Pointer(cConfig))
	}
	var out *C.struct_linkrs_txn_t
	if err := s.fail(C.linkrs_txn_begin_with_config(s.handle, cConfig, &out)); err != nil {
		return nil, err
	}
	txn := &Transaction{handle: out, session: s}
	runtime.SetFinalizer(txn, func(target *Transaction) { _ = target.Close() })
	return txn, nil
}

// SetAutocommit toggles automatic commit mode for the session.
func (s *Session) SetAutocommit(autocommit bool) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return s.fail(C.linkrs_session_set_autocommit(s.handle, C.bool(autocommit)))
}

// GetAutocommit reports whether automatic commit mode is enabled.
func (s *Session) GetAutocommit() (bool, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return bool(C.linkrs_session_get_autocommit(s.handle)), nil
}

// BusyTimeout stores the advisory lock wait timeout in milliseconds.
func (s *Session) BusyTimeout(timeoutMs int) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return s.fail(C.linkrs_busy_timeout(s.handle, C.int(timeoutMs)))
}

// BusyTimeoutGet reads back the advisory busy timeout in milliseconds.
func (s *Session) BusyTimeoutGet() (int, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	value := int(C.linkrs_busy_timeout_get(s.handle))
	if value < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return value, nil
}

// Interrupt requests cooperative cancellation of the running query.
func (s *Session) Interrupt() error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return s.fail(C.linkrs_connection_interrupt(s.handle))
}

// ClearInterrupt clears a previously requested interrupt.
func (s *Session) ClearInterrupt() error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return s.fail(C.linkrs_connection_clear_interrupt(s.handle))
}

// IsInterrupted reports whether an interrupt is pending on the session.
func (s *Session) IsInterrupted() (bool, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	flag := int(C.linkrs_connection_is_interrupted(s.handle))
	if flag < 0 {
		return false, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return flag != 0, nil
}

// Changes returns the rows affected by the most recent operation.
func (s *Session) Changes() (uint64, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return uint64(C.linkrs_session_changes(s.handle)), nil
}

// TotalChanges returns the cumulative rows affected by the session.
func (s *Session) TotalChanges() (uint64, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	return uint64(C.linkrs_session_total_changes(s.handle)), nil
}

// LastInsertVertexID returns the most recently inserted vertex id; when no
// vertex was inserted the C API reports not-found and the error is returned.
func (s *Session) LastInsertVertexID() (uint64, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var id C.uint64_t
	if err := s.fail(C.linkrs_session_last_insert_vertex_id(s.handle, &id)); err != nil {
		return 0, err
	}
	return uint64(id), nil
}

// LastInsertEdgeID returns the most recently inserted edge id; when no edge
// was inserted the C API reports not-found and the error is returned.
func (s *Session) LastInsertEdgeID() (uint64, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var id C.uint64_t
	if err := s.fail(C.linkrs_session_last_insert_edge_id(s.handle, &id)); err != nil {
		return 0, err
	}
	return uint64(id), nil
}

// ExecuteNamedParams runs a query with @name parameters.
func (s *Session) ExecuteNamedParams(query string, params map[string]any) (*Result, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	if len(params) == 0 {
		cQuery := cString(query)
		defer C.free(unsafe.Pointer(cQuery))
		var out *C.struct_linkrs_result_t
		if err := s.fail(C.linkrs_execute(s.handle, cQuery, &out)); err != nil {
			return nil, err
		}
		return newResult(out, s), nil
	}
	names, values, cleanup, err := packNamed(params)
	if err != nil {
		return nil, err
	}
	defer cleanup()
	data, size := valueParts(values)
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := s.fail(C.linkrs_execute_named_params(s.handle, cQuery, namesPtr(names), data, size, &out)); err != nil {
		return nil, err
	}
	return newResult(out, s), nil
}

// ExecuteWithVariables runs a query with @name parameters and $name session
// variable bindings.
func (s *Session) ExecuteWithVariables(query string, params, variables map[string]any) (*Result, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	if len(params) == 0 && len(variables) == 0 {
		cQuery := cString(query)
		defer C.free(unsafe.Pointer(cQuery))
		var out *C.struct_linkrs_result_t
		if err := s.fail(C.linkrs_execute(s.handle, cQuery, &out)); err != nil {
			return nil, err
		}
		return newResult(out, s), nil
	}
	var pNames []*C.char
	var pValues []C.struct_linkrs_value_t
	var pCleanup = func() {}
	if len(params) > 0 {
		var err error
		pNames, pValues, pCleanup, err = packNamed(params)
		if err != nil {
			return nil, err
		}
		defer pCleanup()
	}
	var vNames []*C.char
	var vValues []C.struct_linkrs_value_t
	var vCleanup = func() {}
	if len(variables) > 0 {
		var err error
		vNames, vValues, vCleanup, err = packNamed(variables)
		if err != nil {
			return nil, err
		}
		defer vCleanup()
	}
	pData, pSize := valueParts(pValues)
	vData, vSize := valueParts(vValues)
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := s.fail(C.linkrs_execute_with_variables(s.handle, cQuery, namesPtr(pNames), pData, pSize, namesPtr(vNames), vData, vSize, &out)); err != nil {
		return nil, err
	}
	return newResult(out, s), nil
}

// NewBatch creates a batch inserter bound to this session.
func (s *Session) NewBatch(batchSize int) (*Batch, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var out *C.struct_linkrs_batch_t
	if err := s.fail(C.linkrs_batch_inserter_create(s.handle, C.int(batchSize), &out)); err != nil {
		return nil, err
	}
	return newBatch(out, s), nil
}

// Prepare creates a statement for repeated execution with @name bindings.
func (s *Session) Prepare(sql string) (*Statement, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cSQL := cString(sql)
	defer C.free(unsafe.Pointer(cSQL))
	var out *C.struct_linkrs_stmt_t
	if err := s.fail(C.linkrs_prepare(s.handle, cSQL, &out)); err != nil {
		return nil, err
	}
	return newStatement(out, s), nil
}

// SetVariable assigns a $name session variable.
func (s *Session) SetVariable(name string, value any) error {
	values, cleanup, err := packOne(value)
	if err != nil {
		return err
	}
	defer cleanup()
	data, _ := valueParts(values)
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return s.fail(C.linkrs_session_set_variable(s.handle, cName, data))
}

// GetVariable reads one session variable in engine serde encoding.
func (s *Session) GetVariable(name string) (any, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	var out *C.char
	if err := s.fail(C.linkrs_session_get_variable(s.handle, cName, &out)); err != nil {
		return nil, err
	}
	var value any
	if err := decodeText(out, &value); err != nil {
		return nil, err
	}
	return value, nil
}

// RemoveVariable removes a session variable; reports not-found when absent.
func (s *Session) RemoveVariable(name string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return s.fail(C.linkrs_session_remove_variable(s.handle, cName))
}

// Variables returns all session variables in engine serde encoding.
func (s *Session) Variables() (map[string]any, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	out := C.linkrs_session_variables_snapshot(s.handle)
	if out == nil {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	var snapshot map[string]any
	if err := decodeText(out, &snapshot); err != nil {
		return nil, err
	}
	return snapshot, nil
}

// LoadExtension loads a dynamic UDF library from path.
func (s *Session) LoadExtension(path string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cPath := cString(path)
	defer C.free(unsafe.Pointer(cPath))
	return s.fail(C.linkrs_load_extension(s.handle, cPath))
}

// UnloadExtension unloads a previously loaded dynamic UDF by function name.
func (s *Session) UnloadExtension(name string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return s.fail(C.linkrs_unload_extension(s.handle, cName))
}

// ReloadExtension reloads a loaded extension and reports whether the
// library was actually reloaded.
func (s *Session) ReloadExtension(name string) (bool, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	var reloaded C.int
	if err := s.fail(C.linkrs_reload_extension(s.handle, cName, &reloaded)); err != nil {
		return false, err
	}
	return reloaded != 0, nil
}

// ListExtensions returns all loaded extensions as decoded JSON entries.
func (s *Session) ListExtensions() ([]map[string]any, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	var out *C.char
	if err := s.fail(C.linkrs_list_extensions(s.handle, &out)); err != nil {
		return nil, err
	}
	if out == nil {
		return []map[string]any{}, nil
	}
	var entries []map[string]any
	if err := decodeText(out, &entries); err != nil {
		return nil, err
	}
	if entries == nil {
		entries = []map[string]any{}
	}
	return entries, nil
}

// InstallExtension installs an extension from source and returns its
// registered name, or nil when the engine reported none.
func (s *Session) InstallExtension(source string) (*string, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cSource := cString(source)
	defer C.free(unsafe.Pointer(cSource))
	var out *C.char
	if err := s.fail(C.linkrs_install_extension(s.handle, cSource, &out)); err != nil {
		return nil, err
	}
	if out == nil {
		return nil, nil
	}
	return strPtr(takeString(out)), nil
}

// FulltextSearch searches the fulltext index over (tag, field).
func (s *Session) FulltextSearch(tag, field, query string, limit uint64) ([]map[string]any, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	cField := cString(field)
	defer C.free(unsafe.Pointer(cField))
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.char
	if err := s.fail(C.linkrs_fulltext_search(s.handle, cTag, cField, cQuery, C.uint64_t(limit), &out)); err != nil {
		return nil, err
	}
	var hits []map[string]any
	if err := decodeText(out, &hits); err != nil {
		return nil, err
	}
	if hits == nil {
		hits = []map[string]any{}
	}
	return hits, nil
}

// HybridSearch runs a fused fulltext + vector search over (tag, field).
func (s *Session) HybridSearch(tag, field, strategy string, alpha float32, rrfK uint32,
	perBranchLimit, fusedLimit uint64, yieldFields any, queryText string, vector any) ([]map[string]any, error) {
	yieldText, err := jsonArrayArg(yieldFields)
	if err != nil {
		return nil, err
	}
	vectorText, err := jsonArrayArg(vector)
	if err != nil {
		return nil, err
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	cField := cString(field)
	defer C.free(unsafe.Pointer(cField))
	cStrategy := cString(strategy)
	defer C.free(unsafe.Pointer(cStrategy))
	cYield := cString(yieldText)
	defer C.free(unsafe.Pointer(cYield))
	cQueryText := cString(queryText)
	defer C.free(unsafe.Pointer(cQueryText))
	cVector := cString(vectorText)
	defer C.free(unsafe.Pointer(cVector))
	var out *C.char
	if err := s.fail(C.linkrs_hybrid_search(s.handle, cTag, cField, cStrategy, C.float(alpha),
		C.uint32_t(rrfK), C.uint64_t(perBranchLimit), C.uint64_t(fusedLimit),
		cYield, cQueryText, cVector, &out)); err != nil {
		return nil, err
	}
	var hits []map[string]any
	if err := decodeText(out, &hits); err != nil {
		return nil, err
	}
	if hits == nil {
		hits = []map[string]any{}
	}
	return hits, nil
}

// VectorCreateIndex creates a vector index over (tag, field) and returns
// its collection name, or nil when the engine did not report one.
func (s *Session) VectorCreateIndex(tag, field string, vectorSize uint64, distance string) (*string, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	cField := cString(field)
	defer C.free(unsafe.Pointer(cField))
	cDistance := cString(distance)
	defer C.free(unsafe.Pointer(cDistance))
	var collection *C.char
	if err := s.fail(C.linkrs_vector_create_index(s.handle, cTag, cField,
		C.uint64_t(vectorSize), cDistance, &collection)); err != nil {
		return nil, err
	}
	if collection == nil {
		return nil, nil
	}
	return strPtr(takeString(collection)), nil
}

// VectorDropIndex drops the vector index over (tag, field).
func (s *Session) VectorDropIndex(tag, field string) error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	cField := cString(field)
	defer C.free(unsafe.Pointer(cField))
	return s.fail(C.linkrs_vector_drop_index(s.handle, cTag, cField))
}

// VectorSearch searches the vector index over (tag, field).
func (s *Session) VectorSearch(tag, field string, vector any, limit uint64, threshold float32) ([]map[string]any, error) {
	vectorText, err := jsonArrayArg(vector)
	if err != nil {
		return nil, err
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	cField := cString(field)
	defer C.free(unsafe.Pointer(cField))
	cVector := cString(vectorText)
	defer C.free(unsafe.Pointer(cVector))
	var out *C.char
	if err := s.fail(C.linkrs_vector_search(s.handle, cTag, cField, cVector,
		C.uint64_t(limit), C.float(threshold), &out)); err != nil {
		return nil, err
	}
	var hits []map[string]any
	if err := decodeText(out, &hits); err != nil {
		return nil, err
	}
	if hits == nil {
		hits = []map[string]any{}
	}
	return hits, nil
}

// ExportResultToFile writes an executed result to CSV (0) or JSONL (1),
// returning the number of rows written.
func (s *Session) ExportResultToFile(result *Result, path string, format int) (uint64, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "session is closed")
	}
	result.mu.RLock()
	if result.closed || result.handle == nil {
		result.mu.RUnlock()
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	resultHandle := result.handle
	result.mu.RUnlock()
	cPath := cString(path)
	defer C.free(unsafe.Pointer(cPath))
	var rows C.uint64_t
	if err := s.fail(C.linkrs_export_result_to_file(s.handle, resultHandle, cPath, C.int(format), &rows)); err != nil {
		return 0, err
	}
	return uint64(rows), nil
}

// Result owns one native result handle and keeps its session alive.
type Result struct {
	mu      sync.RWMutex
	handle  *C.struct_linkrs_result_t
	session *Session
	closed  bool
}

func newResult(handle *C.struct_linkrs_result_t, session *Session) *Result {
	res := &Result{handle: handle, session: session}
	runtime.SetFinalizer(res, func(target *Result) { _ = target.Close() })
	return res
}

// Close releases the result handle. Safe to call more than once.
func (r *Result) Close() error {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed {
		return nil
	}
	r.closed = true
	handle := r.handle
	r.handle = nil
	if handle != nil {
		if code := C.linkrs_result_free(handle); code != C.int(CodeOK) {
			return newError(int(code), ExtendedNone, -1, lastMessage())
		}
	}
	return nil
}

// Closed reports whether the result has been closed.
func (r *Result) Closed() bool {
	r.mu.RLock()
	defer r.mu.RUnlock()
	return r.closed
}

// ColumnCount returns the number of columns, or an error when closed.
func (r *Result) ColumnCount() (int, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	count := int(C.linkrs_column_count(r.handle))
	if count < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return count, nil
}

// RowCount returns the number of rows, or an error when closed.
func (r *Result) RowCount() (int, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	count := int(C.linkrs_row_count(r.handle))
	if count < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return count, nil
}

// ColumnNames returns the column names in order.
func (r *Result) ColumnNames() ([]string, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	count := int(C.linkrs_column_count(r.handle))
	if count < 0 {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	names := make([]string, 0, count)
	for i := 0; i < count; i++ {
		out := C.linkrs_column_name(r.handle, C.int(i))
		if out == nil {
			return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
		}
		names = append(names, takeString(out))
	}
	return names, nil
}

// Rows returns all rows as a list of maps via the JSON shortcut.
//
// The engine wraps the payload as a {columns, rows, metadata} envelope;
// the row list is returned. Cell values keep their tagged serde shape.
func (r *Result) Rows() ([]map[string]any, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out *C.char
	if err := r.session.fail(C.linkrs_result_to_json(r.handle, &out)); err != nil {
		return nil, err
	}
	var envelope struct {
		Rows []map[string]any `json:"rows"`
	}
	if err := decodeText(out, &envelope); err != nil {
		return nil, err
	}
	if envelope.Rows == nil {
		envelope.Rows = []map[string]any{}
	}
	return envelope.Rows, nil
}

// Row returns one row as a map via the JSON shortcut.
func (r *Result) Row(index int) (map[string]any, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out *C.char
	if err := r.session.fail(C.linkrs_row_to_json(r.handle, C.int(index), &out)); err != nil {
		return nil, err
	}
	var row map[string]any
	if err := decodeText(out, &row); err != nil {
		return nil, err
	}
	return row, nil
}

// ColumnType returns the linkrs_value_type_t tag of a column.
func (r *Result) ColumnType(index int) (int, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	return int(C.linkrs_column_type(r.handle, C.int(index))), nil
}

// ColumnTypes returns the linkrs_value_type_t tags of every column.
func (r *Result) ColumnTypes() ([]int, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	count := int(C.linkrs_column_count(r.handle))
	if count < 0 {
		return nil, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	types := make([]int, 0, count)
	for i := 0; i < count; i++ {
		types = append(types, int(C.linkrs_column_type(r.handle, C.int(i))))
	}
	return types, nil
}

// ExecutionTimeMs returns the query execution time in milliseconds.
func (r *Result) ExecutionTimeMs() (uint64, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out C.uint64_t
	if err := r.session.fail(C.linkrs_result_execution_time_ms(r.handle, &out)); err != nil {
		return 0, err
	}
	return uint64(out), nil
}

// RowsScanned returns the number of rows scanned while producing the result.
func (r *Result) RowsScanned() (uint64, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out C.uint64_t
	if err := r.session.fail(C.linkrs_result_rows_scanned(r.handle, &out)); err != nil {
		return 0, err
	}
	return uint64(out), nil
}

// CellIsNull reports whether the cell at (row, column index) is an explicit
// NULL. Out-of-range indexes report misuse.
func (r *Result) CellIsNull(row int, col int) (bool, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	flag := int(C.linkrs_cell_is_null(r.handle, C.int(row), C.int(col)))
	if flag < 0 {
		return false, newError(CodeMisuse, ExtendedNone, -1, "cell index out of range")
	}
	return flag == 1, nil
}

// GetInt reads an integer cell by column name.
func (r *Result) GetInt(row int, col string) (int64, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	cCol := cString(col)
	defer C.free(unsafe.Pointer(cCol))
	var out C.int64_t
	if err := r.session.fail(C.linkrs_get_int(r.handle, C.int(row), cCol, &out)); err != nil {
		return 0, err
	}
	return int64(out), nil
}

// GetIntByIndex reads an integer cell by column index.
func (r *Result) GetIntByIndex(row int, col int) (int64, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out C.int64_t
	if err := r.session.fail(C.linkrs_get_int_by_index(r.handle, C.int(row), C.int(col), &out)); err != nil {
		return 0, err
	}
	return int64(out), nil
}

// GetFloat reads a floating-point cell by column name.
func (r *Result) GetFloat(row int, col string) (float64, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	cCol := cString(col)
	defer C.free(unsafe.Pointer(cCol))
	var out C.double
	if err := r.session.fail(C.linkrs_get_float(r.handle, C.int(row), cCol, &out)); err != nil {
		return 0, err
	}
	return float64(out), nil
}

// GetFloatByIndex reads a floating-point cell by column index.
func (r *Result) GetFloatByIndex(row int, col int) (float64, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out C.double
	if err := r.session.fail(C.linkrs_get_float_by_index(r.handle, C.int(row), C.int(col), &out)); err != nil {
		return 0, err
	}
	return float64(out), nil
}

// GetBool reads a boolean cell by column name.
func (r *Result) GetBool(row int, col string) (bool, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	cCol := cString(col)
	defer C.free(unsafe.Pointer(cCol))
	var out C.bool
	if err := r.session.fail(C.linkrs_get_bool(r.handle, C.int(row), cCol, &out)); err != nil {
		return false, err
	}
	return bool(out), nil
}

// GetBoolByIndex reads a boolean cell by column index.
func (r *Result) GetBoolByIndex(row int, col int) (bool, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	var out C.bool
	if err := r.session.fail(C.linkrs_get_bool_by_index(r.handle, C.int(row), C.int(col), &out)); err != nil {
		return false, err
	}
	return bool(out), nil
}

// GetString reads a string cell by column name.
func (r *Result) GetString(row int, col string) (string, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return "", newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	cCol := cString(col)
	defer C.free(unsafe.Pointer(cCol))
	size := C.int(-1)
	ptr := C.linkrs_get_string(r.handle, C.int(row), cCol, &size)
	if ptr == nil {
		return "", newError(CodeMismatch, ExtendedNone, -1, "cell is not a string")
	}
	text := C.GoStringN(ptr, size)
	C.linkrs_free_string(ptr)
	return text, nil
}

// GetStringByIndex reads a string cell by column index.
func (r *Result) GetStringByIndex(row int, col int) (string, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return "", newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	size := C.int(-1)
	ptr := C.linkrs_get_string_by_index(r.handle, C.int(row), C.int(col), &size)
	if ptr == nil {
		return "", newError(CodeMismatch, ExtendedNone, -1, "cell is not a string")
	}
	text := C.GoStringN(ptr, size)
	C.linkrs_free_string(ptr)
	return text, nil
}

// GetBlob reads a binary cell by column name as a copied byte slice.
func (r *Result) GetBlob(row int, col string) ([]byte, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	cCol := cString(col)
	defer C.free(unsafe.Pointer(cCol))
	size := C.int(-1)
	ptr := C.linkrs_get_blob(r.handle, C.int(row), cCol, &size)
	if size < 0 || (size > 0 && ptr == nil) {
		return nil, newError(CodeMismatch, ExtendedNone, -1, "cell is not a blob")
	}
	if size == 0 {
		return []byte{}, nil
	}
	if ptr == nil {
		return nil, newError(CodeMismatch, ExtendedNone, -1, "cell is not a blob")
	}
	return C.GoBytes(unsafe.Pointer(ptr), size), nil
}

// GetBlobByIndex reads a binary cell by column index as a copied byte slice.
func (r *Result) GetBlobByIndex(row int, col int) ([]byte, error) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	if r.closed || r.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "result is closed")
	}
	size := C.int(-1)
	ptr := C.linkrs_get_blob_by_index(r.handle, C.int(row), C.int(col), &size)
	if size < 0 || (size > 0 && ptr == nil) {
		return nil, newError(CodeMismatch, ExtendedNone, -1, "cell is not a blob")
	}
	if size == 0 {
		return []byte{}, nil
	}
	if ptr == nil {
		return nil, newError(CodeMismatch, ExtendedNone, -1, "cell is not a blob")
	}
	return C.GoBytes(unsafe.Pointer(ptr), size), nil
}

// Transaction owns one native transaction handle and keeps its session alive.
type Transaction struct {
	mu      sync.RWMutex
	handle  *C.struct_linkrs_txn_t
	session *Session
	closed  bool
}

// Close frees the transaction handle. Safe to call more than once. Call
// after Commit or Rollback; the handle always needs freeing.
func (t *Transaction) Close() error {
	t.mu.Lock()
	defer t.mu.Unlock()
	if t.closed {
		return nil
	}
	t.closed = true
	handle := t.handle
	t.handle = nil
	if handle != nil {
		C.linkrs_txn_free(handle)
	}
	return nil
}

// Closed reports whether the transaction has been closed.
func (t *Transaction) Closed() bool {
	t.mu.RLock()
	defer t.mu.RUnlock()
	return t.closed
}

// Execute runs a query inside the transaction.
func (t *Transaction) Execute(query string) (*Result, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := t.session.fail(C.linkrs_txn_execute(t.handle, cQuery, &out)); err != nil {
		return nil, err
	}
	return newResult(out, t.session), nil
}

// ExecuteParams runs a parameterized query inside the transaction.
func (t *Transaction) ExecuteParams(query string, params []any) (*Result, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	if len(params) == 0 {
		cQuery := cString(query)
		defer C.free(unsafe.Pointer(cQuery))
		var out *C.struct_linkrs_result_t
		if err := t.session.fail(C.linkrs_txn_execute(t.handle, cQuery, &out)); err != nil {
			return nil, err
		}
		return newResult(out, t.session), nil
	}
	values, done, err := packValues(params)
	if err != nil {
		return nil, err
	}
	defer done[0]()
	data, size := valueParts(values)
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := t.session.fail(C.linkrs_txn_execute_params(t.handle, cQuery, data, size, &out)); err != nil {
		return nil, err
	}
	return newResult(out, t.session), nil
}

// Commit commits the transaction. The handle still needs Close afterwards.
func (t *Transaction) Commit() error {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	return t.session.fail(C.linkrs_txn_commit(t.handle))
}

// Rollback rolls the transaction back. The handle still needs Close afterwards.
func (t *Transaction) Rollback() error {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	return t.session.fail(C.linkrs_txn_rollback(t.handle))
}

// Savepoint creates a savepoint and returns its id, or an error carrying
// the thread-local detail (no status code travels with the id).
func (t *Transaction) Savepoint(name string) (int64, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	id := int64(C.linkrs_txn_savepoint(t.handle, cName))
	if id < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return id, nil
}

// ReleaseSavepoint releases a savepoint by id.
func (t *Transaction) ReleaseSavepoint(id int64) error {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	return t.session.fail(C.linkrs_txn_release_savepoint(t.handle, C.int64_t(id)))
}

// RollbackToSavepoint rolls back to a savepoint by id.
func (t *Transaction) RollbackToSavepoint(id int64) error {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	return t.session.fail(C.linkrs_txn_rollback_to_savepoint(t.handle, C.int64_t(id)))
}

// ExecuteNamedParams runs a query with @name parameters inside the transaction.
func (t *Transaction) ExecuteNamedParams(query string, params map[string]any) (*Result, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	if len(params) == 0 {
		cQuery := cString(query)
		defer C.free(unsafe.Pointer(cQuery))
		var out *C.struct_linkrs_result_t
		if err := t.session.fail(C.linkrs_txn_execute(t.handle, cQuery, &out)); err != nil {
			return nil, err
		}
		return newResult(out, t.session), nil
	}
	names, values, cleanup, err := packNamed(params)
	if err != nil {
		return nil, err
	}
	defer cleanup()
	data, size := valueParts(values)
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := t.session.fail(C.linkrs_txn_execute_named_params(t.handle, cQuery, namesPtr(names), data, size, &out)); err != nil {
		return nil, err
	}
	return newResult(out, t.session), nil
}

// ExecuteWithVariables runs a query with @name parameters and $name session
// variable bindings inside the transaction.
func (t *Transaction) ExecuteWithVariables(query string, params, variables map[string]any) (*Result, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	if len(params) == 0 && len(variables) == 0 {
		cQuery := cString(query)
		defer C.free(unsafe.Pointer(cQuery))
		var out *C.struct_linkrs_result_t
		if err := t.session.fail(C.linkrs_txn_execute(t.handle, cQuery, &out)); err != nil {
			return nil, err
		}
		return newResult(out, t.session), nil
	}
	var pNames []*C.char
	var pValues []C.struct_linkrs_value_t
	if len(params) > 0 {
		var err error
		var cleanup func()
		pNames, pValues, cleanup, err = packNamed(params)
		if err != nil {
			return nil, err
		}
		defer cleanup()
	}
	var vNames []*C.char
	var vValues []C.struct_linkrs_value_t
	if len(variables) > 0 {
		var err error
		var cleanup func()
		vNames, vValues, cleanup, err = packNamed(variables)
		if err != nil {
			return nil, err
		}
		defer cleanup()
	}
	pData, pSize := valueParts(pValues)
	vData, vSize := valueParts(vValues)
	cQuery := cString(query)
	defer C.free(unsafe.Pointer(cQuery))
	var out *C.struct_linkrs_result_t
	if err := t.session.fail(C.linkrs_txn_execute_with_variables(t.handle, cQuery, namesPtr(pNames), pData, pSize, namesPtr(vNames), vData, vSize, &out)); err != nil {
		return nil, err
	}
	return newResult(out, t.session), nil
}

// Info returns the transaction description.
func (t *Transaction) Info() (map[string]any, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	var out *C.char
	if err := t.session.fail(C.linkrs_txn_info(t.handle, &out)); err != nil {
		return nil, err
	}
	var info map[string]any
	if err := decodeText(out, &info); err != nil {
		return nil, err
	}
	return info, nil
}

// ListSavepoints returns the active savepoints of the transaction.
func (t *Transaction) ListSavepoints() ([]map[string]any, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	var out *C.char
	if err := t.session.fail(C.linkrs_txn_list_savepoints(t.handle, &out)); err != nil {
		return nil, err
	}
	var savepoints []map[string]any
	if err := decodeText(out, &savepoints); err != nil {
		return nil, err
	}
	if savepoints == nil {
		savepoints = []map[string]any{}
	}
	return savepoints, nil
}

// FindSavepoint returns the id for name, or -1 when absent.
func (t *Transaction) FindSavepoint(name string) (int64, error) {
	t.mu.RLock()
	defer t.mu.RUnlock()
	if t.closed || t.handle == nil {
		return -1, newError(CodeMisuse, ExtendedNone, -1, "transaction is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return int64(C.linkrs_txn_find_savepoint(t.handle, cName)), nil
}

// Batch owns one native batch inserter handle and keeps its session alive.
type Batch struct {
	mu      sync.RWMutex
	handle  *C.struct_linkrs_batch_t
	session *Session
	closed  bool
}

func newBatch(handle *C.struct_linkrs_batch_t, session *Session) *Batch {
	batch := &Batch{handle: handle, session: session}
	runtime.SetFinalizer(batch, func(target *Batch) { _ = target.Close() })
	return batch
}

// Close releases the batch handle. Safe to call more than once.
func (b *Batch) Close() error {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed {
		return nil
	}
	b.closed = true
	handle := b.handle
	b.handle = nil
	if handle != nil {
		if code := C.linkrs_batch_free(handle); code != C.int(CodeOK) {
			return newError(int(code), ExtendedNone, -1, lastMessage())
		}
	}
	return nil
}

// Closed reports whether the batch has been closed.
func (b *Batch) Closed() bool {
	b.mu.RLock()
	defer b.mu.RUnlock()
	return b.closed
}

// AddVertex buffers one vertex id under a single tag.
func (b *Batch) AddVertex(vid any, tag string) error {
	values, cleanup, err := packOne(vid)
	if err != nil {
		return err
	}
	defer cleanup()
	data, _ := valueParts(values)
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	return b.session.fail(C.linkrs_batch_add_vertex(b.handle, data, cTag))
}

// AddVertices buffers many vertex ids under one tag, in order.
func (b *Batch) AddVertices(vids []any, tag string) error {
	values, cleanup, err := packValues(vids)
	if err != nil {
		return err
	}
	defer cleanup[0]()
	data, size := valueParts(values)
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	cTag := cString(tag)
	defer C.free(unsafe.Pointer(cTag))
	return b.session.fail(C.linkrs_batch_add_vertices(b.handle, data, size, cTag))
}

// AddEdge buffers one edge between two vertex ids.
func (b *Batch) AddEdge(srcVid, dstVid any, edgeType string) error {
	srcValues, srcCleanup, err := packOne(srcVid)
	if err != nil {
		return err
	}
	defer srcCleanup()
	dstValues, dstCleanup, err := packOne(dstVid)
	if err != nil {
		return err
	}
	defer dstCleanup()
	srcData, _ := valueParts(srcValues)
	dstData, _ := valueParts(dstValues)
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	cType := cString(edgeType)
	defer C.free(unsafe.Pointer(cType))
	return b.session.fail(C.linkrs_batch_add_edge(b.handle, srcData, dstData, cType))
}

// AddEdges buffers edges from parallel source and destination slices.
func (b *Batch) AddEdges(srcVids, dstVids []any, edgeType string) error {
	if len(srcVids) != len(dstVids) {
		return newError(CodeMisuse, ExtendedNone, -1, "source and destination counts differ")
	}
	srcValues, srcCleanup, err := packValues(srcVids)
	if err != nil {
		return err
	}
	defer srcCleanup[0]()
	dstValues, dstCleanup, err := packValues(dstVids)
	if err != nil {
		return err
	}
	defer dstCleanup[0]()
	srcData, size := valueParts(srcValues)
	dstData, _ := valueParts(dstValues)
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	cType := cString(edgeType)
	defer C.free(unsafe.Pointer(cType))
	return b.session.fail(C.linkrs_batch_add_edges(b.handle, srcData, dstData, size, cType))
}

// Execute flushes all buffered vertices and edges.
func (b *Batch) Execute() error {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	return b.session.fail(C.linkrs_batch_execute(b.handle))
}

// VerticesInserted reports how many vertices have been inserted.
func (b *Batch) VerticesInserted() (int, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	var count C.int
	if err := b.session.fail(C.linkrs_batch_vertices_inserted(b.handle, &count)); err != nil {
		return 0, err
	}
	return int(count), nil
}

// EdgesInserted reports how many edges have been inserted.
func (b *Batch) EdgesInserted() (int, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	var count C.int
	if err := b.session.fail(C.linkrs_batch_edges_inserted(b.handle, &count)); err != nil {
		return 0, err
	}
	return int(count), nil
}

// BufferedVertices reports how many vertices are waiting to be flushed.
func (b *Batch) BufferedVertices() (int, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	count := int(C.linkrs_batch_buffered_vertices(b.handle))
	if count < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return count, nil
}

// BufferedEdges reports how many edges are waiting to be flushed.
func (b *Batch) BufferedEdges() (int, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	count := int(C.linkrs_batch_buffered_edges(b.handle))
	if count < 0 {
		return 0, newError(CodeError, ExtendedNone, -1, lastMessage())
	}
	return count, nil
}

// Result returns the batch counters and recorded errors.
func (b *Batch) Result() (map[string]any, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "batch is closed")
	}
	var out *C.char
	if err := b.session.fail(C.linkrs_batch_result_json(b.handle, &out)); err != nil {
		return nil, err
	}
	var result map[string]any
	if err := decodeText(out, &result); err != nil {
		return nil, err
	}
	return result, nil
}

// Statement owns one native prepared statement handle and keeps its session
// alive. Statements must be closed before their session.
type Statement struct {
	mu      sync.RWMutex
	handle  *C.struct_linkrs_stmt_t
	session *Session
	closed  bool
}

func newStatement(handle *C.struct_linkrs_stmt_t, session *Session) *Statement {
	stmt := &Statement{handle: handle, session: session}
	runtime.SetFinalizer(stmt, func(target *Statement) { _ = target.Close() })
	return stmt
}

// Close releases the statement handle. Safe to call more than once.
func (s *Statement) Close() error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.closed {
		return nil
	}
	s.closed = true
	handle := s.handle
	s.handle = nil
	if handle != nil {
		C.linkrs_stmt_free(handle)
	}
	return nil
}

// Closed reports whether the statement has been closed.
func (s *Statement) Closed() bool {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.closed
}

// Bind binds one @name parameter; rebinding replaces the previous value.
func (s *Statement) Bind(name string, value any) error {
	values, cleanup, err := packOne(value)
	if err != nil {
		return err
	}
	defer cleanup()
	data, _ := valueParts(values)
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	cName := cString(name)
	defer C.free(unsafe.Pointer(cName))
	return s.session.fail(C.linkrs_stmt_bind(s.handle, cName, data))
}

// BindMany merges a map of @name bindings into the statement.
func (s *Statement) BindMany(params map[string]any) error {
	if len(params) == 0 {
		return nil
	}
	names, values, cleanup, err := packNamed(params)
	if err != nil {
		return err
	}
	defer cleanup()
	data, size := valueParts(values)
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	return s.session.fail(C.linkrs_stmt_bind_many(s.handle, namesPtr(names), data, size))
}

// ClearBindings removes every bound parameter.
func (s *Statement) ClearBindings() error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	return s.session.fail(C.linkrs_stmt_clear_bindings(s.handle))
}

// Reset clears all bindings for re-execution.
func (s *Statement) Reset() error {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	return s.session.fail(C.linkrs_stmt_reset(s.handle))
}

// Execute runs the statement with its current bindings.
func (s *Statement) Execute() (*Result, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	var out *C.struct_linkrs_result_t
	if err := s.session.fail(C.linkrs_stmt_execute(s.handle, &out)); err != nil {
		return nil, err
	}
	return newResult(out, s.session), nil
}

// ExecuteUpdate runs the statement and returns the number of rows returned.
func (s *Statement) ExecuteUpdate() (uint64, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	var changes C.uint64_t
	if err := s.session.fail(C.linkrs_stmt_execute_update(s.handle, &changes)); err != nil {
		return 0, err
	}
	return uint64(changes), nil
}

// ParamCount returns the number of distinct @name parameters.
func (s *Statement) ParamCount() (int, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	var count C.int
	if err := s.session.fail(C.linkrs_stmt_param_count(s.handle, &count)); err != nil {
		return 0, err
	}
	return int(count), nil
}

// ParamName returns the parameter name at a zero-based index, or nil when
// the index is out of range.
func (s *Statement) ParamName(index int) (*string, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	out := C.linkrs_stmt_param_name(s.handle, C.int(index))
	if out == nil {
		return nil, nil
	}
	return strPtr(takeString(out)), nil
}

// ParamNames returns every parameter name in prepare-text order.
func (s *Statement) ParamNames() ([]string, error) {
	count, err := s.ParamCount()
	if err != nil {
		return nil, err
	}
	names := make([]string, 0, count)
	for i := 0; i < count; i++ {
		name, err := s.ParamName(i)
		if err != nil {
			return nil, err
		}
		if name != nil {
			names = append(names, *name)
		}
	}
	return names, nil
}

// ExecuteRepeated executes once per parameter object in batches, returning
// the total rows returned by the successful passes.
func (s *Statement) ExecuteRepeated(batches any) (uint64, error) {
	text, err := jsonText(batches)
	if err != nil {
		return 0, err
	}
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	cBatches := cString(text)
	defer C.free(unsafe.Pointer(cBatches))
	var total C.uint64_t
	if err := s.session.fail(C.linkrs_stmt_execute_repeated(s.handle, cBatches, &total)); err != nil {
		return 0, err
	}
	return uint64(total), nil
}

// Query returns the SQL text the statement was prepared from.
func (s *Statement) Query() (*string, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.handle == nil {
		return nil, newError(CodeMisuse, ExtendedNone, -1, "statement is closed")
	}
	out := C.linkrs_stmt_query(s.handle)
	if out == nil {
		return nil, nil
	}
	return strPtr(takeString(out)), nil
}

// BusyHandler owns one native busy-handler handle. The caller drives the
// retry accounting explicitly; the engine never invokes it.
type BusyHandler struct {
	mu     sync.RWMutex
	handle *C.struct_linkrs_busy_handler_t
	closed bool
}

// NewBusyHandler creates a busy handler with timeoutMs milliseconds; zero
// means no wait.
func NewBusyHandler(timeoutMs int) (*BusyHandler, error) {
	handle := C.linkrs_busy_handler_create(C.int(timeoutMs))
	if handle == nil {
		return nil, newError(CodeNoMem, ExtendedNone, -1, "failed to allocate busy handler")
	}
	handler := &BusyHandler{handle: handle}
	runtime.SetFinalizer(handler, func(target *BusyHandler) { _ = target.Close() })
	return handler, nil
}

// Close releases the busy handler. Safe to call more than once.
func (b *BusyHandler) Close() error {
	b.mu.Lock()
	defer b.mu.Unlock()
	if b.closed {
		return nil
	}
	b.closed = true
	handle := b.handle
	b.handle = nil
	if handle != nil {
		if code := C.linkrs_busy_handler_free(handle); code != C.int(CodeOK) {
			return newError(int(code), ExtendedNone, -1, lastMessage())
		}
	}
	return nil
}

// Closed reports whether the busy handler has been closed.
func (b *BusyHandler) Closed() bool {
	b.mu.RLock()
	defer b.mu.RUnlock()
	return b.closed
}

// Handle records one busy wait step; true means keep waiting, false means
// the timeout expired.
func (b *BusyHandler) Handle() (bool, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "busy handler is closed")
	}
	return C.linkrs_busy_handler_handle(b.handle) != 0, nil
}

// IsTimeout reports whether the busy timeout has expired.
func (b *BusyHandler) IsTimeout() (bool, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return false, newError(CodeMisuse, ExtendedNone, -1, "busy handler is closed")
	}
	return C.linkrs_busy_handler_is_timeout(b.handle) != 0, nil
}

// RetryCount returns the number of retry steps recorded so far.
func (b *BusyHandler) RetryCount() (uint32, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "busy handler is closed")
	}
	return uint32(C.linkrs_busy_handler_retry_count(b.handle)), nil
}

// ElapsedMs returns elapsed milliseconds since creation or the last reset.
func (b *BusyHandler) ElapsedMs() (uint64, error) {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return 0, newError(CodeMisuse, ExtendedNone, -1, "busy handler is closed")
	}
	return uint64(C.linkrs_busy_handler_elapsed_ms(b.handle)), nil
}

// Reset resets the retry count and elapsed timer.
func (b *BusyHandler) Reset() error {
	b.mu.RLock()
	defer b.mu.RUnlock()
	if b.closed || b.handle == nil {
		return newError(CodeMisuse, ExtendedNone, -1, "busy handler is closed")
	}
	code := C.linkrs_busy_handler_reset(b.handle)
	if code != C.int(CodeOK) {
		return newError(int(code), ExtendedNone, -1, lastMessage())
	}
	return nil
}
