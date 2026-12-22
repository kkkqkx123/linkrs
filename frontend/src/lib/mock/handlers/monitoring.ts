/**
 * Mock handlers for monitoring and transaction endpoints
 * (`/v1/statistics/**`, `/v1/transactions**`, `/v1/sync/**`, `/v1/config`).
 *
 * Transactions are a real state machine: begin/commit/rollback/savepoints all
 * mutate the store, the transaction list and metrics are derived from it, and
 * the counters move as the console runs transaction control statements.
 */

import { MockFailure, type MockEntry, type MockRegistry } from '../index';
import { faultFor } from '../scenario';
import {
	databaseOverview,
	overviewSnapshot,
	queryStats,
	searchStats,
	systemResources,
	transactionMetrics,
} from '../statistics';
import {
	abortTransaction,
	beginTransaction,
	commitTransaction,
	createSavepoint,
	defaultSession,
	findTransaction,
	getStore,
	releaseSavepoint,
	requireActiveTransaction,
	requireTransaction,
	rollbackToSavepoint,
	rollbackTransaction,
	transactionBytes,
	type MockTransaction,
} from '../store';

function transactionRow(txn: MockTransaction) {
	const bytes = transactionBytes(txn);
	return {
		transaction_id: txn.transaction_id,
		state: txn.state,
		owner: txn.owner,
		elapsed_ms: Date.now() - txn.started_at,
		last_activity_ms: Date.now() - txn.last_activity,
		rollback_only: txn.rollback_only,
		staged_bytes: bytes.staged_bytes,
		undo_bytes: bytes.undo_bytes,
		blocking_reason: txn.blocking_reason,
		read_timestamp: txn.started_at,
		write_timestamp: txn.started_at,
	};
}

function syncStatus() {
	const outbox = getStore().outbox;
	return {
		is_running: true,
		dlq_size: outbox.dead_letters.length,
		unrecovered_dlq_size: outbox.dead_letters.length,
		outbox_pending: outbox.pending,
		outbox_leased: outbox.leased,
		outbox_retries: outbox.retries,
		outbox_dead_lettered: outbox.dead_lettered,
		outbox_persist_operations: outbox.persist_operations,
		outbox_lock_wait_nanos: outbox.lock_wait_nanos,
		outbox_oldest_event_age_ms: outbox.oldest_event_age_ms,
		outbox_write_amplification_bytes: outbox.write_amplification_bytes,
	};
}

export const monitoringHandlers: MockRegistry = {
	'GET /v1/statistics/overview': (() =>
		overviewSnapshot(0)) satisfies MockEntry,

	'GET /v1/statistics/system': (() => systemResources()) satisfies MockEntry,

	'GET /v1/statistics/database': (() => databaseOverview()) satisfies MockEntry,

	'GET /v1/statistics/queries': (() => queryStats()) satisfies MockEntry,

	'GET /v1/statistics/queries/{trace_id}': ((ctx) => {
		const fault = faultFor('monitoring');
		if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
		const traceId = String(ctx.path.trace_id ?? '');
		const query = getStore().queries.find(
			(entry) => `mock-trace-${entry.query_id}` === traceId,
		);
		const source = query ?? getStore().queries[0];
		return {
			trace_id: traceId,
			session_id: source?.session_id ?? 0,
			query: source?.query ?? 'MATCH (n) RETURN n',
			status: source?.status ?? 'finished',
			duration_ms: source?.duration_ms ?? 12,
			result_count: 4,
			plan_node_count: 4,
			stages: { parse_ms: 0.4, plan_ms: 1.2, optimize_ms: 0.8, execute_ms: 9 },
			executors: [
				{
					executor_type: 'GraphScan',
					rows: 5,
					duration_ms: 2,
					memory_bytes: 4096,
				},
				{
					executor_type: 'Project',
					rows: 4,
					duration_ms: 1,
					memory_bytes: 1024,
				},
			],
		};
	}) satisfies MockEntry,

	'GET /v1/statistics/search': (() => searchStats()) satisfies MockEntry,

	'GET /v1/statistics/freeze': {
		enabled: true,
		freeze_count: 2,
		last_freeze_duration_ms: 14,
		current_delta_edges: 3,
		total_frozen_edges: 128,
		message: null,
	} satisfies MockEntry,

	'POST /v1/statistics/freeze': {
		status: 'triggered',
		message: 'background freeze triggered',
	} satisfies MockEntry,

	'GET /v1/statistics/migration': { status: 'idle' } satisfies MockEntry,

	'GET /v1/transactions/metrics': (() =>
		transactionMetrics()) satisfies MockEntry,

	'POST /v1/transactions': ((ctx) => {
		const fault = faultFor('transaction');
		if (fault) throw new MockFailure(fault.status, fault.code, fault.message);
		const body = (ctx.body ?? {}) as { read_only?: unknown };
		const session = defaultSession();
		if (session.transaction_id !== null) {
			throw new MockFailure(
				409,
				'TRANSACTION_ALREADY_ACTIVE',
				'Session already owns an active transaction',
			);
		}
		const txn = beginTransaction(session, {
			read_only: body.read_only === true,
		});
		// An explicit HTTP transaction is not bound to the calling session; the
		// console owns its own transaction through BEGIN/COMMIT statements.
		session.transaction_id = null;
		txn.owner = 'admin';
		txn.session_id = 0;
		return { transaction_id: txn.transaction_id, status: 'Active' };
	}) satisfies MockEntry,

	'GET /v1/transactions': (() =>
		getStore()
			.transactions.filter((txn) => txn.state === 'active')
			.map(transactionRow)) satisfies MockEntry,

	'GET /v1/transactions/{id}/savepoints': ((ctx) => {
		const txn = requireTransaction(Number(ctx.path.id ?? 0));
		return txn.savepoints.map((savepoint) => ({
			id: savepoint.id,
			name: savepoint.name,
			created_at: savepoint.created_at,
		}));
	}) satisfies MockEntry,

	'POST /v1/transactions/{id}/savepoints': ((ctx) => {
		const txn = requireActiveTransaction(Number(ctx.path.id ?? 0));
		const body = (ctx.body ?? {}) as { name?: unknown };
		const name = typeof body.name === 'string' ? body.name : null;
		const savepoint = createSavepoint(txn, name);
		return { savepoint_id: savepoint.id, transaction_id: txn.transaction_id };
	}) satisfies MockEntry,

	'POST /v1/transactions/{id}/savepoints/{sid}/rollback': ((ctx) => {
		const txn = requireActiveTransaction(Number(ctx.path.id ?? 0));
		const savepoint = rollbackToSavepoint(txn, Number(ctx.path.sid ?? 0));
		return {
			transaction_id: txn.transaction_id,
			savepoint_id: savepoint.id,
			message: `rolled back to savepoint ${savepoint.id}`,
		};
	}) satisfies MockEntry,

	'DELETE /v1/transactions/{id}/savepoints/{sid}': ((ctx) => {
		const txn = requireActiveTransaction(Number(ctx.path.id ?? 0));
		releaseSavepoint(txn, Number(ctx.path.sid ?? 0));
		return { success: true, savepoint_id: Number(ctx.path.sid ?? 0) };
	}) satisfies MockEntry,

	'POST /v1/transactions/{id}/commit': ((ctx) => {
		const txn = requireActiveTransaction(Number(ctx.path.id ?? 0));
		commitTransaction(txn.transaction_id);
		return { transaction_id: txn.transaction_id, message: 'committed' };
	}) satisfies MockEntry,

	'POST /v1/transactions/{id}/rollback': ((ctx) => {
		const txn = requireActiveTransaction(Number(ctx.path.id ?? 0));
		rollbackTransaction(txn.transaction_id);
		return { transaction_id: txn.transaction_id, message: 'rolled back' };
	}) satisfies MockEntry,

	'POST /v1/transactions/{id}/kill': ((ctx) => {
		const txn = requireTransaction(Number(ctx.path.id ?? 0));
		abortTransaction(txn.transaction_id);
		return { transaction_id: txn.transaction_id, message: 'killed' };
	}) satisfies MockEntry,

	'POST /v1/transactions/{id}/outbox/retry': ((ctx) => {
		const txn = findTransaction(Number(ctx.path.id ?? 0));
		const retried = txn ? 1 : 0;
		const outbox = getStore().outbox;
		outbox.retries += retried;
		outbox.pending = Math.max(0, outbox.pending - retried);
		return { retried, delivered: retried };
	}) satisfies MockEntry,

	'GET /v1/sync/status': (() => syncStatus()) satisfies MockEntry,

	'GET /v1/config': (() => getStore().config) satisfies MockEntry,
};
