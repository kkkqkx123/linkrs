/**
 * In-memory state backing the mock API.
 *
 * The mock used to answer every request from frozen fixtures, which made
 * write-then-read flows untestable: an UPDATE reported success while the list
 * it was supposed to change stayed the same. This module keeps one mutable
 * dataset instead, so handlers, the statement engine and the transaction
 * state machine all observe the same state. Reloading the page reseeds it.
 */

import { MockFailure } from './index';
import {
	demoEdgeTypes,
	demoEdges,
	demoFulltextIndex,
	demoIndexes,
	demoSpace,
	demoTags,
	demoUsers,
	demoVectorIndex,
	demoVertices,
	type MockEdge,
	type MockEdgeType,
	type MockIndex,
	type MockTag,
	type MockUser,
	type MockVertex,
} from './fixtures';

export interface SpaceData {
	name: string;
	vid_type: string;
	tags: MockTag[];
	edge_types: MockEdgeType[];
	indexes: MockIndex[];
	vertices: MockVertex[];
	edges: MockEdge[];
	next_tag_id: number;
	next_edge_type_id: number;
	next_index_id: number;
}

export interface MockSession {
	session_id: number;
	username: string;
	space_name: string;
	graph_addr: string;
	timezone: string;
	created_at: number;
	variables: Record<string, unknown>;
	transaction_id: number | null;
}

export interface Savepoint {
	id: number;
	name: string | null;
	created_at: string;
	data: SpaceData;
}

export interface MockTransaction {
	transaction_id: number;
	session_id: number;
	owner: string;
	space: string;
	state: 'active' | 'committed' | 'rolled_back' | 'aborted';
	read_only: boolean;
	started_at: number;
	last_activity: number;
	rollback_only: boolean;
	blocking_reason: string | null;
	data: SpaceData;
	baseline_bytes: number;
	savepoints: Savepoint[];
	next_savepoint_id: number;
}

export interface MockQueryRecord {
	query_id: number;
	session_id: number;
	user_name: string;
	space_name: string;
	status: string;
	duration_ms: number;
	query: string;
}

export interface VectorPoint {
	doc_id: string;
	vector: number[];
	payload: Record<string, unknown>;
}

export interface MockVectorIndex {
	name: string;
	space_id: number;
	tag_name: string;
	field_name: string;
	vector_size: number;
	distance: string;
	status: string;
	points: VectorPoint[];
}

export interface MockFulltextIndex {
	name: string;
	space_id: number;
	tag_name: string;
	field_name: string;
}

export type BatchStatus =
	'created' | 'running' | 'completed' | 'failed' | 'cancelled';

export interface BatchRecord {
	batch_id: string;
	space: string;
	batch_type: string;
	status: BatchStatus;
	items: Record<string, unknown>[];
	created_at: string;
	updated_at: string;
	result: Record<string, unknown> | null;
}

export interface ImportRecord {
	job_id: string;
	space: string;
	status: string;
	rows_imported: number;
	rows_failed: number;
	started_at: string;
	completed_at: string | null;
}

export interface OutboxState {
	pending: number;
	leased: number;
	retries: number;
	dead_lettered: number;
	dead_letters: Record<string, unknown>[];
	degraded_ranges: Record<string, unknown>[];
	persist_operations: number;
	lock_wait_nanos: number;
	oldest_event_age_ms: number;
	write_amplification_bytes: number;
	frontier_lag: number;
	retention_lsn: number;
}

export interface StoreState {
	spaces: SpaceData[];
	users: MockUser[];
	sessions: MockSession[];
	transactions: MockTransaction[];
	counters: {
		begun: number;
		committed: number;
		rolled_back: number;
		aborted: number;
		timeout: number;
		conflict: number;
		disconnect: number;
		recovery_abort: number;
		cleanup_failure: number;
	};
	vector_indexes: MockVectorIndex[];
	fulltext_indexes: MockFulltextIndex[];
	queries: MockQueryRecord[];
	batches: BatchRecord[];
	imports: ImportRecord[];
	outbox: OutboxState;
	config: Record<string, Record<string, unknown>>;
	config_defaults: Record<string, Record<string, unknown>>;
	next_ids: {
		session: number;
		transaction: number;
		query: number;
		batch: number;
		import: number;
		cursor: number;
	};
	cursors: Record<
		number,
		{ columns: string[]; rows: Record<string, unknown>[]; offset: number }
	>;
}

const SEED_CONFIG: Record<string, Record<string, unknown>> = {
	server: { bind: '127.0.0.1:9758', log_level: 'info' },
	monitoring: { poll_interval_ms: 10000 },
	query: { timeout_secs: 30, row_limit: 10000 },
	vector: {
		enabled: true,
		engine: 'qdrant',
		connection: {
			host: 'localhost',
			port: 6333,
			use_tls: false,
			transport: 'http',
		},
		embedding: { model: 'mock-embedding' },
		rerank: { model: 'mock-rerank' },
	},
	fulltext: {
		enabled: true,
		default_engine: 'tantivy',
		index_path: '/data/fulltext',
		tantivy: { tokenizer: 'default' },
	},
};

function clone<T>(value: T): T {
	return structuredClone(value);
}

function seedSpace(): SpaceData {
	return {
		name: demoSpace,
		vid_type: 'STRING',
		tags: clone(demoTags),
		edge_types: clone(demoEdgeTypes),
		indexes: clone(demoIndexes),
		vertices: clone(demoVertices),
		edges: clone(demoEdges),
		next_tag_id: demoTags.length + 1,
		next_edge_type_id: demoEdgeTypes.length + 1,
		next_index_id: demoIndexes.length + 1,
	};
}

/** Deterministic pseudo embedding so vector search returns stable scores. */
function pseudoVector(seed: string, size: number): number[] {
	let state = 2166136261;
	for (const char of seed) {
		state ^= char.charCodeAt(0);
		state = Math.imul(state, 16777619) >>> 0;
	}
	const vector: number[] = [];
	for (let index = 0; index < size; index += 1) {
		state = (Math.imul(state, 1103515245) + 12345) >>> 0;
		vector.push((state % 2000) / 1000 - 1);
	}
	return vector;
}

function seedVectorPoints(
	data: SpaceData,
	spec: { tag_name: string; vector_size: number },
): VectorPoint[] {
	return data.vertices
		.filter((vertex) => vertex.tag === spec.tag_name)
		.map((vertex) => ({
			doc_id: vertex.id,
			vector: pseudoVector(vertex.id, spec.vector_size),
			payload: { vid: vertex.id, ...vertex.properties },
		}));
}

function seedState(): StoreState {
	const space = seedSpace();
	return {
		spaces: [space],
		users: clone(demoUsers),
		sessions: [
			{
				session_id: 424242,
				username: 'demo',
				space_name: demoSpace,
				graph_addr: 'mock://graph',
				timezone: 'UTC',
				created_at: Math.floor(Date.now() / 1000),
				variables: {},
				transaction_id: null,
			},
		],
		transactions: [],
		counters: {
			begun: 12,
			committed: 11,
			rolled_back: 1,
			aborted: 0,
			timeout: 0,
			conflict: 0,
			disconnect: 0,
			recovery_abort: 0,
			cleanup_failure: 0,
		},
		vector_indexes: [
			{
				...clone(demoVectorIndex),
				status: 'green',
				points: seedVectorPoints(space, demoVectorIndex),
			},
		],
		fulltext_indexes: [
			{
				...clone(demoFulltextIndex),
			},
		],
		queries: [
			{
				query_id: 1,
				session_id: 424242,
				user_name: 'demo',
				space_name: demoSpace,
				status: 'running',
				duration_ms: 1200,
				query: 'MATCH (p:person)-[:knows*1..3]->(q:person) RETURN p, q',
			},
		],
		batches: [],
		imports: [],
		outbox: {
			pending: 3,
			leased: 1,
			retries: 1,
			dead_lettered: 0,
			dead_letters: [],
			degraded_ranges: [],
			persist_operations: 90211,
			lock_wait_nanos: 142000,
			oldest_event_age_ms: 210,
			write_amplification_bytes: 536870912,
			frontier_lag: 0,
			retention_lsn: 0,
		},
		config: clone(SEED_CONFIG),
		config_defaults: clone(SEED_CONFIG),
		next_ids: {
			session: 424243,
			transaction: 700001,
			query: 2,
			batch: 1,
			import: 1,
			cursor: 900001,
		},
		cursors: {},
	};
}

let state: StoreState = seedState();

/** Current mutable state. Handlers may mutate it directly. */
export function getStore(): StoreState {
	return state;
}

/** Discard every mutation and restore the seeded dataset. */
export function resetStore(): void {
	state = seedState();
}

/** Deep copy of the whole store, used to validate statements without effects. */
export function snapshotStore(): StoreState {
	return structuredClone(state);
}

export function restoreStore(snapshot: StoreState): void {
	state = snapshot;
}

export function nowSeconds(): number {
	return Math.floor(Date.now() / 1000);
}

export function nextId(kind: keyof StoreState['next_ids']): number {
	const id = state.next_ids[kind];
	state.next_ids[kind] = id + 1;
	return id;
}

export function isoNow(offsetMs = 0): string {
	return new Date(Date.now() + offsetMs)
		.toISOString()
		.replace(/\.\d{3}Z$/, 'Z');
}

/** Look up a space by name; the only space in the store when omitted. */
export function findSpace(name?: string | null): SpaceData | undefined {
	if (!name) return state.spaces[0];
	return state.spaces.find((space) => space.name === name);
}

export function requireSpace(name?: string | null): SpaceData {
	const space = findSpace(name);
	if (!space) {
		throw new MockFailure(
			404,
			'SPACE_NOT_FOUND',
			`Space ${name} does not exist`,
		);
	}
	return space;
}

export function spaceById(id: number): SpaceData | undefined {
	return state.spaces[id - 1];
}

export function findVertex(
	space: SpaceData,
	vid: string,
): MockVertex | undefined {
	return space.vertices.find((vertex) => vertex.id === vid);
}

export function requireTag(space: SpaceData, name: string): MockTag {
	const tag = space.tags.find((entry) => entry.name === name);
	if (!tag) {
		throw new MockFailure(404, 'TAG_NOT_FOUND', `Tag ${name} does not exist`);
	}
	return tag;
}

export function requireEdgeType(space: SpaceData, name: string): MockEdgeType {
	const edgeType = space.edge_types.find((entry) => entry.name === name);
	if (!edgeType) {
		throw new MockFailure(
			404,
			'EDGE_TYPE_NOT_FOUND',
			`Edge type ${name} does not exist`,
		);
	}
	return edgeType;
}

export function verticesOfTag(space: SpaceData, tag: string): MockVertex[] {
	return space.vertices.filter((vertex) => vertex.tag === tag);
}

// --- sessions -------------------------------------------------------------

export function findSession(
	id: number | null | undefined,
): MockSession | undefined {
	if (id === null || id === undefined) return undefined;
	return state.sessions.find((session) => session.session_id === id);
}

/** Session used when a caller omits `session_id` (matching the seeded login). */
export function defaultSession(): MockSession {
	return state.sessions[0] ?? createSession('demo', demoSpace);
}

/**
 * Most recently created session. Login responses do not carry a session id on
 * the request side, so identity-only endpoints resolve the newest one.
 */
export function latestSession(): MockSession | undefined {
	return state.sessions[state.sessions.length - 1];
}

export function requireSession(id: number): MockSession {
	const session = findSession(id);
	if (!session) {
		throw new MockFailure(
			404,
			'SESSION_NOT_FOUND',
			`Session ${id} does not exist`,
		);
	}
	return session;
}

export function createSession(
	username: string,
	spaceName: string,
): MockSession {
	const session: MockSession = {
		session_id: nextId('session'),
		username,
		space_name: spaceName,
		graph_addr: 'mock://graph',
		timezone: 'UTC',
		created_at: nowSeconds(),
		variables: {},
		transaction_id: null,
	};
	state.sessions.push(session);
	return session;
}

export function removeSession(id: number): void {
	const session = findSession(id);
	if (
		session?.transaction_id !== null &&
		session?.transaction_id !== undefined
	) {
		abortTransaction(session.transaction_id);
	}
	state.sessions = state.sessions.filter((entry) => entry.session_id !== id);
}

/** Dataset a session reads and writes: its transaction copy or the live one. */
export function datasetForSession(session: MockSession): SpaceData {
	if (session.transaction_id !== null) {
		const txn = findTransaction(session.transaction_id);
		if (txn && txn.state === 'active') return txn.data;
	}
	return requireSpace(session.space_name);
}

// --- transactions ---------------------------------------------------------

export function findTransaction(id: number): MockTransaction | undefined {
	return state.transactions.find((txn) => txn.transaction_id === id);
}

export function requireTransaction(id: number): MockTransaction {
	const txn = findTransaction(id);
	if (!txn) {
		throw new MockFailure(
			404,
			'TRANSACTION_NOT_FOUND',
			`Transaction ${id} does not exist`,
		);
	}
	return txn;
}

export function requireActiveTransaction(id: number): MockTransaction {
	const txn = requireTransaction(id);
	if (txn.state !== 'active') {
		throw new MockFailure(
			409,
			'INVALID_TRANSACTION_STATE',
			`Transaction ${id} is ${txn.state}`,
		);
	}
	return txn;
}

function spaceBytes(space: SpaceData): number {
	return JSON.stringify({ v: space.vertices, e: space.edges }).length;
}

export function beginTransaction(
	session: MockSession,
	options: { read_only?: boolean } = {},
): MockTransaction {
	const space = requireSpace(session.space_name);
	const txn: MockTransaction = {
		transaction_id: nextId('transaction'),
		session_id: session.session_id,
		owner: session.username,
		space: space.name,
		state: 'active',
		read_only: options.read_only === true,
		started_at: Date.now(),
		last_activity: Date.now(),
		rollback_only: false,
		blocking_reason: null,
		data: clone(space),
		baseline_bytes: spaceBytes(space),
		savepoints: [],
		next_savepoint_id: 1,
	};
	state.transactions.push(txn);
	state.counters.begun += 1;
	session.transaction_id = txn.transaction_id;
	return txn;
}

export function touchTransaction(txn: MockTransaction): void {
	txn.last_activity = Date.now();
}

export function commitTransaction(id: number): MockTransaction {
	const txn = requireActiveTransaction(id);
	const live = requireSpace(txn.space);
	const index = state.spaces.indexOf(live);
	state.spaces[index] = clone(txn.data);
	txn.state = 'committed';
	txn.savepoints = [];
	state.counters.committed += 1;
	unbindSessions(txn);
	return txn;
}

export function rollbackTransaction(id: number): MockTransaction {
	const txn = requireActiveTransaction(id);
	txn.state = 'rolled_back';
	txn.savepoints = [];
	state.counters.rolled_back += 1;
	unbindSessions(txn);
	return txn;
}

export function abortTransaction(id: number): MockTransaction | undefined {
	const txn = findTransaction(id);
	if (!txn) return undefined;
	if (txn.state === 'active') {
		txn.state = 'aborted';
		txn.savepoints = [];
		state.counters.aborted += 1;
		unbindSessions(txn);
	}
	return txn;
}

function unbindSessions(txn: MockTransaction): void {
	for (const session of state.sessions) {
		if (session.transaction_id === txn.transaction_id) {
			session.transaction_id = null;
		}
	}
}

export function createSavepoint(
	txn: MockTransaction,
	name: string | null,
): Savepoint {
	const savepoint: Savepoint = {
		id: txn.next_savepoint_id,
		name,
		created_at: isoNow(),
		data: clone(txn.data),
	};
	txn.next_savepoint_id += 1;
	txn.savepoints.push(savepoint);
	touchTransaction(txn);
	return savepoint;
}

export function rollbackToSavepoint(
	txn: MockTransaction,
	savepointId: number,
): Savepoint {
	const savepoint = txn.savepoints.find((entry) => entry.id === savepointId);
	if (!savepoint) {
		throw new MockFailure(
			404,
			'SAVEPOINT_NOT_FOUND',
			`Savepoint ${savepointId} does not exist`,
		);
	}
	txn.data = clone(savepoint.data);
	txn.savepoints = txn.savepoints.filter((entry) => entry.id <= savepointId);
	touchTransaction(txn);
	return savepoint;
}

export function releaseSavepoint(
	txn: MockTransaction,
	savepointId: number,
): void {
	const exists = txn.savepoints.some((entry) => entry.id === savepointId);
	if (!exists) {
		throw new MockFailure(
			404,
			'SAVEPOINT_NOT_FOUND',
			`Savepoint ${savepointId} does not exist`,
		);
	}
	txn.savepoints = txn.savepoints.filter((entry) => entry.id !== savepointId);
	touchTransaction(txn);
}

/** Staged/undo byte gauges for the transaction monitoring fields. */
export function transactionBytes(txn: MockTransaction): {
	staged_bytes: number;
	undo_bytes: number;
} {
	const current = spaceBytes(txn.data);
	const staged = Math.max(0, current - txn.baseline_bytes);
	return { staged_bytes: staged, undo_bytes: staged };
}

export function activeTransactions(): MockTransaction[] {
	return state.transactions.filter((txn) => txn.state === 'active');
}

// --- retrieval ------------------------------------------------------------

function cosine(a: number[], b: number[]): number {
	const size = Math.min(a.length, b.length);
	let dot = 0;
	let normA = 0;
	let normB = 0;
	for (let index = 0; index < size; index += 1) {
		dot += a[index] * b[index];
		normA += a[index] * a[index];
		normB += b[index] * b[index];
	}
	if (normA === 0 || normB === 0) return 0;
	return dot / (Math.sqrt(normA) * Math.sqrt(normB));
}

export function findVectorIndex(name: string): MockVectorIndex | undefined {
	return state.vector_indexes.find((index) => index.name === name);
}

/** Refresh vector points from the current dataset after a write. */
export function reindexVector(index: MockVectorIndex, space: SpaceData): void {
	index.points = seedVectorPoints(space, index);
}

export function searchVector(params: {
	index: MockVectorIndex;
	vector?: number[] | null;
	text?: string | null;
	limit: number;
}): { doc_id: string; score: number; payload: Record<string, unknown> }[] {
	const { index, vector, text, limit } = params;
	let scored = index.points.map((point) => ({
		doc_id: point.doc_id,
		score:
			vector && vector.length > 0
				? cosine(point.vector, vector)
				: text
					? textualScore(point.payload, text)
					: 0,
		payload: point.payload,
	}));
	if (text && !vector) {
		scored = scored.filter((entry) => entry.score > 0);
	}
	return scored
		.sort((left, right) => right.score - left.score)
		.slice(0, Math.max(1, limit))
		.map((entry) => ({
			doc_id: entry.doc_id,
			score: Number(entry.score.toFixed(4)),
			payload: entry.payload,
		}));
}

function textualScore(payload: Record<string, unknown>, text: string): number {
	const needle = text.toLowerCase();
	let hits = 0;
	for (const value of Object.values(payload)) {
		if (typeof value !== 'string') continue;
		const lower = value.toLowerCase();
		if (!lower.includes(needle)) continue;
		hits += lower.split(needle).length - 1;
	}
	return hits === 0 ? 0 : Math.min(0.99, 0.5 + hits / 10);
}

export function findFulltextIndex(name: string): MockFulltextIndex | undefined {
	return state.fulltext_indexes.find((index) => index.name === name);
}

export function searchFulltext(params: {
	index: MockFulltextIndex;
	space: SpaceData;
	text: string;
	limit: number;
}): { doc_id: string; score: number; highlights: string[] }[] {
	const { index, space, text, limit } = params;
	const needle = text.toLowerCase();
	const hits: { doc_id: string; score: number; highlights: string[] }[] = [];
	for (const vertex of verticesOfTag(space, index.tag_name)) {
		const value = vertex.properties[index.field_name];
		if (typeof value !== 'string') continue;
		const occurrences = value.toLowerCase().split(needle).length - 1;
		if (occurrences === 0) continue;
		hits.push({
			doc_id: vertex.id,
			score: Number(Math.min(0.99, 0.4 + occurrences / 5).toFixed(4)),
			highlights: [value],
		});
	}
	return hits
		.sort((left, right) => right.score - left.score)
		.slice(0, Math.max(1, limit));
}
