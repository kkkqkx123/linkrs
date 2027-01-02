export type Value = null | boolean | number | bigint | string | Uint8Array;
export type Params = Value[] | Record<string, Value>;

export class LinkrsError extends Error {
  code: number;
  extended: number;
  offset?: number;
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class BusyError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class ReadonlyError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class NotFoundError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class SchemaError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class ConstraintError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class TypeMismatchError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class MisuseError extends LinkrsError {
  constructor(message: string, code?: number, extended?: number, offset?: number);
}

export class Config {
  private constructor(handle: unknown);
  static create(): Config;
  static forFile(path: string): Config;
  static memory(): Config;
  get closed(): boolean;
  setCacheSize(sizeMb: number): void;
  setTimeout(timeoutMs: number): void;
  setReadOnly(readOnly: boolean): void;
  setCreateIfMissing(create: boolean): void;
  setEnableWal(enable: boolean): void;
  setCheckpointOnClose(enable: boolean): void;
  setSyncMode(mode: number): void;
  setVectorEnabled(enable: boolean): void;
  setVectorLocalDir(directory: string): void;
  setVectorQdrant(client: Record<string, unknown> | string): void;
  isMemory(): boolean;
  getPath(): string | null;
  close(): void;
  [Symbol.dispose](): void;
}

export interface Statistics {
  lastChanges: bigint;
  totalChanges: bigint;
  lastInsertVertexId: bigint;
  lastInsertEdgeId: bigint;
}

export interface MigrationReport {
  success: boolean;
  stepsCompleted: bigint;
  rowsMigrated: bigint;
  errors: unknown[];
}

export class Result {
  private constructor(handle: unknown, session: Session);
  get closed(): boolean;
  close(): void;
  [Symbol.dispose](): void;
  columnCount(): number;
  rowCount(): number;
  columnNames(): string[];
  columnType(index: number): number;
  columnTypes(): number[];
  executionTimeMs(): bigint;
  rowsScanned(): bigint;
  rows(): Record<string, unknown>[];
  row(index: number): Record<string, unknown>;
  cellIsNull(row: number, col: number): boolean;
  getInt(row: number, col: string): bigint;
  getIntByIndex(row: number, index: number): bigint;
  getFloat(row: number, col: string): number;
  getFloatByIndex(row: number, index: number): number;
  getBool(row: number, col: string): boolean;
  getBoolByIndex(row: number, index: number): boolean;
  getString(row: number, col: string): string;
  getStringByIndex(row: number, index: number): string;
  getBlob(row: number, col: string): Buffer;
  getBlobByIndex(row: number, index: number): Buffer;
}

export class Transaction {
  private constructor(handle: unknown, session: Session);
  get closed(): boolean;
  close(): void;
  [Symbol.dispose](): void;
  execute(query: string): Result;
  executeParams(query: string, params?: Params): Result;
  executeNamedParams(query: string, params?: Record<string, Value>): Result;
  executeWithVariables(
    query: string,
    params?: Record<string, Value>,
    variables?: Record<string, Value>,
  ): Result;
  commit(): void;
  rollback(): void;
  savepoint(name: string): bigint;
  releaseSavepoint(id: bigint | number): void;
  rollbackToSavepoint(id: bigint | number): void;
  info(): Record<string, unknown>;
  listSavepoints(): Record<string, unknown>[];
  findSavepoint(name: string): bigint;
}

export class Batch {
  private constructor(handle: unknown, session: Session);
  get closed(): boolean;
  close(): void;
  [Symbol.dispose](): void;
  addVertex(vid: Value, tag: string): void;
  addVertices(vids: Value[], tag: string): void;
  addEdge(srcVid: Value, dstVid: Value, edgeType: string): void;
  addEdges(
    edges: Array<[Value, Value]> | Array<{ src: Value; dst: Value }> | unknown[],
    edgeType: string,
  ): void;
  execute(): void;
  verticesInserted(): bigint;
  edgesInserted(): bigint;
  bufferedVertices(): number;
  bufferedEdges(): number;
  result(): Record<string, unknown>;
}

export class Statement {
  private constructor(handle: unknown, session: Session);
  get closed(): boolean;
  close(): void;
  [Symbol.dispose](): void;
  bind(name: string, value: Value): void;
  bindMany(params: Record<string, Value>): void;
  clearBindings(): void;
  reset(): void;
  execute(): Result;
  executeUpdate(): bigint;
  paramCount(): number;
  paramName(index: number): string | null;
  paramNames(): string[];
  executeRepeated(batches: unknown): bigint;
  query(): string | null;
}

export class BusyHandler {
  constructor(timeoutMs: number);
  get closed(): boolean;
  close(): void;
  [Symbol.dispose](): void;
  handle(): boolean;
  isTimeout(): boolean;
  retryCount(): number;
  elapsedMs(): bigint;
  reset(): void;
}

export class FunctionContext {
  argCount(): number;
  resultType(): number;
  userData(): bigint;
  arg(index: number): Value;
  args(): Value[];
  setResult(value: Value): void;
  setError(message: string): void;
}

export type ScalarCallback = (context: FunctionContext, args: Value[]) => Value;
export type AggregateStepCallback = (context: FunctionContext, args: Value[]) => unknown;
export type AggregateFinalCallback = (context: FunctionContext) => Value;
export type TraceCallback = (sql: string) => void;
export type CommitHook = () => boolean;
export type RollbackHook = () => void;
export type UpdateHook = (
  operation: number,
  database: string | null,
  table: string | null,
  rowid: bigint,
) => void;

export class Session {
  private constructor(handle: unknown, database: Database);
  get closed(): boolean;
  close(): void;
  [Symbol.dispose](): void;
  createFunction(
    name: string,
    argc: number,
    callback: ScalarCallback,
    destroy?: (() => void) | null,
  ): void;
  createAggregate(
    name: string,
    argc: number,
    step: AggregateStepCallback,
    final: AggregateFinalCallback,
    destroy?: (() => void) | null,
  ): void;
  deleteFunction(name: string): void;
  setTrace(callback: TraceCallback | null): void;
  setCommitHook(callback: CommitHook | null): void;
  setRollbackHook(callback: RollbackHook | null): void;
  setUpdateHook(callback: UpdateHook | null): void;
  useSpace(name: string): void;
  currentSpace(): string | null;
  execute(query: string): Result;
  executeParams(query: string, params?: Params): Result;
  validateQuery(query: string): void;
  explainQuery(query: string): Result;
  statistics(): Statistics;
  begin(): Transaction;
  beginReadonly(): Transaction;
  beginWithConfig(config?: Record<string, unknown> | string | null): Transaction;
  setAutocommit(enabled: boolean): void;
  getAutocommit(): boolean;
  busyTimeout(timeoutMs: number): void;
  busyTimeoutGet(): number;
  interrupt(): void;
  clearInterrupt(): void;
  isInterrupted(): boolean;
  changes(): bigint;
  totalChanges(): bigint;
  lastInsertVertexId(): bigint;
  lastInsertEdgeId(): bigint;
  executeNamedParams(query: string, params?: Record<string, Value>): Result;
  executeWithVariables(
    query: string,
    params?: Record<string, Value>,
    variables?: Record<string, Value>,
  ): Result;
  batch(batchSize?: number): Batch;
  prepare(sql: string): Statement;
  loadExtension(path: string): void;
  unloadExtension(name: string): void;
  reloadExtension(name: string): boolean;
  listExtensions(): Record<string, unknown>[];
  installExtension(source: string): string | null;
  setVariable(name: string, value: Value): void;
  getVariable(name: string): unknown;
  removeVariable(name: string): void;
  variables(): Record<string, unknown>;
  fulltextSearch(
    tag: string,
    field: string,
    query: string,
    limit?: number,
  ): Record<string, unknown>[];
  hybridSearch(
    tag: string,
    field: string,
    strategy?: string,
    alpha?: number,
    rrfK?: number,
    perBranchLimit?: number,
    fusedLimit?: number,
    yieldFields?: unknown,
    queryText?: string,
    vector?: unknown,
  ): Record<string, unknown>[];
  vectorCreateIndex(
    tag: string,
    field: string,
    vectorSize: number,
    distance?: string,
  ): string | null;
  vectorDropIndex(tag: string, field: string): void;
  vectorSearch(
    tag: string,
    field: string,
    vector: unknown,
    limit?: number,
    threshold?: number,
  ): Record<string, unknown>[];
  exportResultToFile(result: Result, path: string, format?: number): bigint;
}

export class Database {
  private constructor(handle: unknown);
  static open(path: string): Database;
  static openMemory(): Database;
  static openWithConfig(config: Config): Database;
  static libversion(): string;
  get closed(): boolean;
  get lastCode(): number;
  get lastMessage(): string;
  close(): void;
  [Symbol.dispose](): void;
  session(): Session;
  createSpace(
    name: string,
    partitions?: number,
    replicas?: number,
    vidType?: string | null,
    comment?: string | null,
  ): void;
  dropSpace(name: string): void;
  listSpaces(): string[];
  getSpace(name: string): Record<string, unknown> | null;
  createTag(space: string, name: string, properties?: unknown): void;
  dropTag(space: string, name: string): void;
  listTags(space: string): string[];
  getTag(space: string, name: string): Record<string, unknown> | null;
  createEdgeType(space: string, name: string, properties?: unknown): void;
  dropEdgeType(space: string, name: string): void;
  listEdgeTypes(space: string): string[];
  getEdgeType(space: string, name: string): Record<string, unknown> | null;
  getConfigValue(section: string, key: string): string | null;
  updateConfigValue(section: string, key: string, value: string): void;
  resetConfigValue(section: string, key: string): void;
  bulkUpdateConfig(updates: Record<string, string> | string): void;
  overview(): Record<string, unknown>;
  exportToFile(query: string, path: string, format?: number): bigint;
  killTransaction(txnId: bigint | number): void;
  transactionCount(): number;
  transactionList(): Record<string, unknown>[];
  transactionMetrics(): Record<string, unknown>;
  labelVersionHistory(
    space: string,
    label: string,
    isEdge?: boolean,
  ): Record<string, unknown> | null;
  appliedVersions(space: string, label: string, isEdge?: boolean): bigint[] | number[];
  migrationPlan(
    space: string,
    label: string,
    isEdge?: boolean,
    fromVersion?: bigint | number,
    toVersion?: bigint | number,
    expandContract?: boolean,
  ): Record<string, unknown>;
  migrationExecute(plan: string | Record<string, unknown>): MigrationReport;
  migrationRollback(plan: string | Record<string, unknown>): MigrationReport;
}
