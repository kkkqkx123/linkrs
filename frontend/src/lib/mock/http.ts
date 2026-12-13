/**
 * Raw transport for endpoints that cannot go through the typed JSON client:
 * SSE streams, multipart upload and file download.
 *
 * The preview client implements the same `rawFetch` contract as the real one,
 * so services keep one code path and the production SSE/frame parsers run in
 * preview mode instead of being bypassed by a mode flag.
 */

import { faultFor, mockDelay, scenarioWantsError } from './scenario';
import {
	migrationStreamResponse,
	monitoringStreamResponse,
	queryStreamResponse,
} from './stream';
import { exportTransfer, importTransfer } from './transfer';

function jsonResponse(payload: unknown, status = 200): Response {
	return new Response(JSON.stringify(payload), {
		status,
		headers: { 'content-type': 'application/json' },
	});
}

function errorResponse(
	status: number,
	code: string,
	message: string,
): Response {
	return jsonResponse({ error: { code, message } }, status);
}

function requestBodyText(init?: RequestInit): string {
	const body = init?.body;
	if (typeof body === 'string') return body;
	if (body === null || body === undefined) return '';
	return String(body);
}

export async function mockRawFetch(
	path: string,
	init?: RequestInit,
): Promise<Response> {
	const url = new URL(path, 'http://mock.invalid');
	const method = (init?.method ?? 'GET').toUpperCase();
	if (scenarioWantsError()) {
		return errorResponse(
			503,
			'SERVICE_UNAVAILABLE',
			'Mock error scenario is active',
		);
	}
	if (method === 'POST' && url.pathname === '/v1/query/stream') {
		const body = JSON.parse(requestBodyText(init) || '{}') as Record<
			string,
			unknown
		>;
		return queryStreamResponse(body, init?.signal);
	}
	if (method === 'GET' && url.pathname === '/v1/statistics/stream') {
		return monitoringStreamResponse(
			Number(url.searchParams.get('interval_ms') ?? 2000),
			init?.signal,
		);
	}
	if (method === 'GET' && url.pathname.startsWith('/v1/migration/stream/')) {
		const [, , , , space = '', label = ''] = url.pathname.split('/');
		return migrationStreamResponse({
			space: decodeURIComponent(space),
			label: decodeURIComponent(label),
			isEdge: url.searchParams.get('is_edge') === 'true',
			signal: init?.signal,
		});
	}
	if (method === 'POST' && url.pathname === '/v1/import') {
		await mockDelay();
		const fault = faultFor('transfer');
		if (fault) return errorResponse(fault.status, fault.code, fault.message);
		const body = init?.body;
		if (!(body instanceof FormData)) {
			return errorResponse(
				400,
				'INVALID_REQUEST',
				'Import expects a multipart form',
			);
		}
		try {
			return jsonResponse(await importTransfer(body));
		} catch (error) {
			return errorResponse(
				400,
				'IMPORT_FAILED',
				error instanceof Error ? error.message : 'Import failed',
			);
		}
	}
	if (method === 'GET' && url.pathname === '/v1/export') {
		await mockDelay();
		const fault = faultFor('transfer');
		if (fault) return errorResponse(fault.status, fault.code, fault.message);
		return exportTransfer(url.searchParams);
	}
	return errorResponse(
		404,
		'NOT_FOUND',
		`No mock transport for ${method} ${url.pathname}`,
	);
}
