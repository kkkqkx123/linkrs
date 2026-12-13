/**
 * SSE frame generators for the preview transport.
 *
 * Services keep their real stream parsers; the preview client only swaps the
 * transport (`rawFetch`) and answers with the same wire frames the backend
 * emits. Generating frames from the statement engine means streaming exercises
 * the real code path — multi-statement cards, per-statement errors, ordering
 * and cancellation all behave like production, instead of a hard-coded row
 * fixture inside each service.
 */

import type { StatementResult } from './engine';
import { runStatement } from './engine';
import { faultFor } from './scenario';
import { overviewSnapshot } from './statistics';
import {
	datasetForSession,
	defaultSession,
	findSession,
	type MockSession,
} from './store';

interface Frame {
	event: string;
	data?: unknown;
	delayMs?: number;
}

function sleep(ms: number, signal?: AbortSignal | null): Promise<void> {
	if (ms <= 0) return Promise.resolve();
	return new Promise((resolve) => {
		const timer = setTimeout(resolve, ms);
		signal?.addEventListener(
			'abort',
			() => {
				clearTimeout(timer);
				resolve();
			},
			{ once: true },
		);
	});
}

/** Build an SSE response that drains `frames` one pull at a time. */
function sseResponse(frames: Frame[], signal?: AbortSignal | null): Response {
	const encoder = new TextEncoder();
	let index = 0;
	const body = new ReadableStream<Uint8Array>({
		async pull(controller) {
			if (signal?.aborted) {
				controller.close();
				return;
			}
			const frame = frames[index];
			if (!frame) {
				controller.close();
				return;
			}
			index += 1;
			await sleep(frame.delayMs ?? 25, signal);
			if (signal?.aborted) {
				controller.close();
				return;
			}
			const data =
				frame.data === undefined ? '' : `data: ${JSON.stringify(frame.data)}\n`;
			controller.enqueue(encoder.encode(`event: ${frame.event}\n${data}\n`));
		},
		cancel() {
			index = frames.length;
		},
	});
	return new Response(body, {
		status: 200,
		headers: {
			'content-type': 'text/event-stream',
			'cache-control': 'no-cache',
		},
	});
}

export interface QueryStreamRequest {
	query?: unknown;
	session_id?: unknown;
	statements?: unknown;
	parameters?: unknown;
	session_variables?: unknown;
	fail_fast?: unknown;
}

/**
 * Frames for `POST /v1/query/stream`: one begin/schema/rows/metadata/end group
 * per statement, an `error` frame for failing statements, then `done`.
 */
export function queryStreamFrames(body: QueryStreamRequest): Frame[] {
	const sessionId =
		typeof body.session_id === 'number' ? body.session_id : undefined;
	const session: MockSession = findSession(sessionId) ?? defaultSession();
	const statements = Array.isArray(body.statements)
		? body.statements.filter(
				(entry): entry is string => typeof entry === 'string',
			)
		: [typeof body.query === 'string' ? body.query : ''];
	const failFast = body.fail_fast !== false;
	const ctx = {
		session,
		parameters: (body.parameters ?? {}) as Record<string, unknown>,
		sessionVariables: (body.session_variables ?? {}) as Record<string, unknown>,
	};
	const frames: Frame[] = [];
	if (faultFor('stream')) {
		frames.push({
			event: 'error',
			data: {
				code: 'STREAM_UNAVAILABLE',
				message: 'Mock fault injection: query stream unavailable',
				stmt: 0,
			},
		});
		frames.push({ event: 'done' });
		return frames;
	}
	let failed = false;
	statements.forEach((statement, stmt) => {
		if (failed && failFast) return;
		frames.push({
			event: 'statement_begin',
			data: { index: stmt, query: statement },
		});
		let result: StatementResult | null = null;
		let failure: { code: string; message: string } | null = null;
		try {
			result = runStatement(statement, ctx);
		} catch (error) {
			failure = {
				code: (error as { code?: string }).code ?? 'EXECUTION_ERROR',
				message: error instanceof Error ? error.message : String(error),
			};
		}
		if (failure) {
			failed = true;
			frames.push({
				event: 'statement_end',
				data: {
					index: stmt,
					success: false,
					rows_returned: 0,
					execution_time_ms: 1,
					code: failure.code,
					message: failure.message,
				},
			});
			frames.push({
				event: 'error',
				data: { code: failure.code, message: failure.message, stmt },
			});
			return;
		}
		const outcome = result as StatementResult;
		frames.push({
			event: 'schema',
			data: {
				columns: outcome.columns,
				column_count: outcome.columns.length,
				stmt,
			},
		});
		outcome.rows.forEach((row, rowIndex) => {
			frames.push({ event: 'row', data: { row, index: rowIndex, stmt } });
		});
		frames.push({
			event: 'metadata',
			data: {
				rows_returned: outcome.rows.length,
				execution_time_ms: Math.max(1, outcome.rows.length),
				stmt,
			},
		});
		frames.push({
			event: 'statement_end',
			data: {
				index: stmt,
				success: true,
				rows_returned: outcome.rows.length,
				execution_time_ms: Math.max(1, outcome.rows.length),
				code: null,
				message: null,
			},
		});
	});
	frames.push({ event: 'done' });
	return frames;
}

export function queryStreamResponse(
	body: QueryStreamRequest,
	signal?: AbortSignal | null,
): Response {
	return sseResponse(queryStreamFrames(body), signal);
}

/** Frames for `GET /v1/statistics/stream`: one snapshot per interval. */
export function monitoringStreamResponse(
	intervalMs: number,
	signal?: AbortSignal | null,
): Response {
	const period = Math.max(500, Math.min(intervalMs, 30000));
	const frames: Frame[] = [];
	if (faultFor('monitoring')) {
		frames.push({
			event: 'error',
			data: { message: 'Mock fault injection: statistics stream unavailable' },
		});
		return sseResponse(frames, signal);
	}
	for (let tick = 0; tick < 60; tick += 1) {
		frames.push({
			event: 'snapshot',
			data: overviewSnapshot(tick),
			delayMs: tick === 0 ? 10 : period,
		});
	}
	return sseResponse(frames, signal);
}

/** Frames for `GET /v1/migration/stream/{space}/{label}`. */
export function migrationStreamResponse(params: {
	space: string;
	label: string;
	isEdge: boolean;
	signal?: AbortSignal | null;
}): Response {
	const { space, label, isEdge, signal } = params;
	const session = defaultSession();
	const vertices = datasetForSession(session).vertices.length;
	const frames: Frame[] = [];
	if (faultFor('transfer')) {
		frames.push({
			event: 'failed',
			data: { error: 'Mock fault injection: migration unavailable' },
		});
		return sseResponse(frames, signal);
	}
	frames.push({
		event: 'started',
		data: {
			plan_hash: `mock-${space}-${label}`,
			space,
			label,
			is_edge: isEdge,
		},
	});
	const steps = 3;
	for (let step = 0; step < steps; step += 1) {
		frames.push({ event: 'step_started', data: { step_idx: step } });
		frames.push({
			event: 'step_completed',
			data: { step_idx: step, rows: Math.max(1, Math.ceil(vertices / steps)) },
			delayMs: 180,
		});
	}
	frames.push({
		event: 'completed',
		data: {
			success: true,
			steps_completed: steps,
			rows_migrated: vertices,
			errors: [],
		},
	});
	return sseResponse(frames, signal);
}
