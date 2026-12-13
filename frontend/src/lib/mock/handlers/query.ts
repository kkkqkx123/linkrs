/**
 * Mock handlers for query execution and cursor endpoints (`/v1/query**`).
 *
 * Statements run through the mock engine against the store. Unsupported
 * statements return an explicit error instead of an empty success, so the
 * console reports what the mock cannot do rather than pretending it worked.
 */

import { MockFailure, type MockEntry, type MockRegistry } from '../index';
import { faultFor, scenarioIsEmpty } from '../scenario';
import {
	planFor,
	runStatement,
	StatementError,
	validateStatement,
	type ExecContext,
	type StatementResult,
} from '../engine';
import {
	defaultSession,
	findSession,
	getStore,
	nextId,
	type MockSession,
} from '../store';

interface QueryBody {
	query?: unknown;
	session_id?: unknown;
	statements?: unknown;
	parameters?: unknown;
	session_variables?: unknown;
	need_estimate?: unknown;
}

function sessionFor(value: unknown): MockSession {
	const id = typeof value === 'number' ? value : undefined;
	return findSession(id) ?? defaultSession();
}

function contextFor(body: QueryBody): ExecContext {
	return {
		session: sessionFor(body.session_id),
		parameters: (body.parameters ?? {}) as Record<string, unknown>,
		sessionVariables: (body.session_variables ?? {}) as Record<string, unknown>,
	};
}

function rowLimit(): number {
	const configured = getStore().config.query?.row_limit;
	return typeof configured === 'number' && configured > 0 ? configured : 10000;
}

function successResponse(
	result: StatementResult,
	startedAt: number,
): Record<string, unknown> {
	const limit = rowLimit();
	const truncated = result.rows.length > limit;
	const rows = truncated ? result.rows.slice(0, limit) : result.rows;
	const elapsed = Math.max(1, Date.now() - startedAt);
	return {
		success: true,
		data: {
			columns: result.columns,
			rows,
			row_count: rows.length,
			column_types: [],
		},
		metadata: {
			execution_time_ms: elapsed,
			result_row_count: result.row_count,
			rows_returned: rows.length,
			plan_node_count: result.plan_node_count,
			trace_id: `mock-trace-${nextId('query')}`,
			truncated: truncated || undefined,
			stages: {
				parse_ms: 0.2,
				validate_ms: 0.1,
				plan_ms: 0.6,
				optimize_ms: 0.3,
				execute_ms: Math.max(0.1, elapsed - 1),
			},
		},
	};
}

function errorResponse(error: unknown): Record<string, unknown> {
	const statementError = error as StatementError;
	return {
		success: false,
		error: {
			code: statementError.code ?? 'EXECUTION_ERROR',
			message: statementError.message,
			position: statementError.position ?? null,
		},
		metadata: { execution_time_ms: 1, result_row_count: 0 },
	};
}

function executeOne(
	statement: string,
	ctx: ExecContext,
): Record<string, unknown> {
	const fault = faultFor('query');
	if (fault) {
		return {
			success: false,
			error: { code: fault.code, message: fault.message, position: null },
			metadata: { execution_time_ms: 1, result_row_count: 0 },
		};
	}
	const startedAt = Date.now();
	try {
		const result = runStatement(statement, ctx);
		// The `empty` scenario keeps the real columns but drops the rows, so
		// empty-state rendering is exercised without a second fixture.
		const rows = scenarioIsEmpty() ? [] : result.rows;
		return successResponse(
			{ ...result, rows, row_count: rows.length },
			startedAt,
		);
	} catch (error) {
		return errorResponse(error);
	}
}

export const queryHandlers: MockRegistry = {
	'POST /v1/query': ((ctx) => {
		const body = (ctx.body ?? {}) as QueryBody;
		const query = typeof body.query === 'string' ? body.query : '';
		return executeOne(query, contextFor(body));
	}) satisfies MockEntry,

	'POST /v1/query/batch': ((ctx) => {
		const body = (ctx.body ?? {}) as QueryBody;
		const statements = Array.isArray(body.statements)
			? body.statements.filter(
					(entry): entry is string => typeof entry === 'string',
				)
			: [];
		const context = contextFor(body);
		return {
			results: statements.map((statement) => executeOne(statement, context)),
		};
	}) satisfies MockEntry,

	'POST /v1/query/validate': ((ctx) => {
		const body = (ctx.body ?? {}) as QueryBody;
		const query = typeof body.query === 'string' ? body.query : '';
		if (!query.trim()) {
			return {
				valid: false,
				message: 'Statement is empty',
				estimated_rows: null,
			};
		}
		const outcome = validateStatement(query, contextFor(body));
		return {
			valid: outcome.valid,
			message: outcome.message,
			estimated_rows:
				body.need_estimate === true ? outcome.estimatedRows : null,
		};
	}) satisfies MockEntry,

	'POST /v1/query/explain': ((ctx) => {
		const body = (ctx.body ?? {}) as QueryBody;
		const query = typeof body.query === 'string' ? body.query : '';
		if (!query.trim()) {
			return {
				success: false,
				error: {
					code: 'EMPTY_QUERY',
					message: 'EXPLAIN needs a statement',
					position: null,
				},
			};
		}
		const plan = planFor(query);
		return {
			success: true,
			data: { columns: ['plan'], rows: [{ plan: plan.text }], row_count: 1 },
			metadata: {
				execution_time_ms: 2,
				result_row_count: 1,
				plan_node_count: plan.nodes,
				trace_id: `mock-trace-${nextId('query')}`,
				stages: {
					parse_ms: 0.2,
					plan_ms: 0.6,
					optimize_ms: 0.3,
					execute_ms: 0,
				},
			},
		};
	}) satisfies MockEntry,

	'POST /v1/query/cursor/open': ((ctx) => {
		const body = (ctx.body ?? {}) as QueryBody;
		const query = typeof body.query === 'string' ? body.query : '';
		if (!query.trim()) {
			throw new MockFailure(400, 'EMPTY_QUERY', 'Cursor query is empty');
		}
		let result: StatementResult;
		try {
			result = runStatement(query, contextFor(body));
		} catch (error) {
			const statementError = error as StatementError;
			throw new MockFailure(
				400,
				statementError.code ?? 'EXECUTION_ERROR',
				statementError.message,
			);
		}
		const cursorId = nextId('cursor');
		getStore().cursors[cursorId] = {
			columns: result.columns,
			rows: result.rows,
			offset: 0,
		};
		return { cursor_id: cursorId, columns: result.columns };
	}) satisfies MockEntry,

	'POST /v1/query/cursor/fetch': ((ctx) => {
		const body = (ctx.body ?? {}) as {
			cursor_id?: unknown;
			page_size?: unknown;
		};
		const cursorId = Number(body.cursor_id ?? 0);
		const cursor = getStore().cursors[cursorId];
		if (!cursor) {
			throw new MockFailure(
				400,
				'CURSOR_NOT_FOUND',
				`Cursor ${cursorId} is not open`,
			);
		}
		const pageSize =
			typeof body.page_size === 'number' && body.page_size > 0
				? Math.floor(body.page_size)
				: 100;
		const rows = cursor.rows.slice(cursor.offset, cursor.offset + pageSize);
		cursor.offset += rows.length;
		return {
			columns: cursor.columns,
			rows,
			has_more: cursor.offset < cursor.rows.length,
			returned: rows.length,
			stages: null,
			trace_id: `mock-trace-${cursorId}`,
		};
	}) satisfies MockEntry,

	'POST /v1/query/cursor/close': ((ctx) => {
		const body = (ctx.body ?? {}) as { cursor_id?: unknown };
		const cursorId = Number(body.cursor_id ?? 0);
		const existed = cursorId in getStore().cursors;
		delete getStore().cursors[cursorId];
		return { closed: existed };
	}) satisfies MockEntry,

	'GET /v1/queries': (() => {
		const rows = getStore()
			.queries.filter((query) => query.status === 'running')
			.map((query) => ({ ...query }));
		return {
			success: true,
			data: {
				columns: [
					'query_id',
					'session_id',
					'user_name',
					'space_name',
					'status',
					'duration_ms',
					'query',
				],
				rows,
				row_count: rows.length,
			},
			metadata: { execution_time_ms: 1, result_row_count: rows.length },
		};
	}) satisfies MockEntry,

	'POST /v1/sessions/{id}/queries/{qid}/kill': ((ctx) => {
		const queryId = Number(ctx.path.qid ?? 0);
		getStore().queries = getStore().queries.filter(
			(query) => query.query_id !== queryId,
		);
		return {
			session_id: Number(ctx.path.id ?? 0),
			query_id: queryId,
			status: 'killed',
		};
	}) satisfies MockEntry,
};
