import { describe, it } from 'node:test';
import assert from 'node:assert/strict';
import {
	ApiError,
	call,
	createRawFetch,
	failureMessage,
	isAbortError,
	isSessionDead,
	readFailure,
	toApiError,
	throwTransportError,
	toCodedApiError,
	unwrap,
} from './errorCore.ts';

describe('failureMessage', () => {
	it('reads string, structured, and plain message payloads', () => {
		assert.deepEqual(failureMessage({ error: 'bad input' }, 400), {
			message: 'bad input',
		});
		assert.deepEqual(
			failureMessage({ error: { code: 'NOT_FOUND', message: 'missing' } }, 404),
			{ message: 'missing', code: 'NOT_FOUND' },
		);
		assert.deepEqual(failureMessage({ message: 'oops' }, 500), {
			message: 'oops',
		});
		assert.deepEqual(failureMessage(null, 503), { message: 'HTTP 503' });
	});
});

describe('isSessionDead', () => {
	it('detects expired sessions without invalidating password rotation', () => {
		assert.equal(isSessionDead(401), true);
		assert.equal(isSessionDead(403, 'unauthenticated'), true);
		assert.equal(isSessionDead(403, 'account_locked'), true);
		assert.equal(isSessionDead(403, 'password_change_required'), false);
		assert.equal(isSessionDead(404, 'NOT_FOUND'), false);
	});
});

describe('toApiError', () => {
	it('preserves ApiError instances and error metadata', () => {
		const original = new ApiError('gone', 410, 'EXPIRED');
		assert.equal(toApiError(original), original);

		const typed = Object.assign(new Error('denied'), {
			status: 403,
			code: 'FORBIDDEN',
		});
		const normalized = toApiError(typed, 'fallback');
		assert.equal(normalized.status, 403);
		assert.equal(normalized.code, 'FORBIDDEN');
		assert.equal(normalized.message, 'denied');

		const unknown = toApiError('raw', 'fallback');
		assert.equal(unknown.message, 'fallback');
		assert.equal(unknown.status, 0);
	});
});

describe('throwTransportError', () => {
	it('normalizes untyped network failures to NETWORK_ERROR', () => {
		assert.throws(
			() => throwTransportError(new TypeError('Failed to fetch')),
			(error: unknown) => {
				assert.ok(error instanceof ApiError);
				assert.equal(error.status, 0);
				assert.equal(error.code, 'NETWORK_ERROR');
				assert.equal(error.message, 'Failed to fetch');
				return true;
			},
		);
		assert.throws(
			() => throwTransportError('offline', 'Connection unavailable'),
			(error: unknown) =>
				error instanceof ApiError &&
				error.code === 'NETWORK_ERROR' &&
				error.message === 'Connection unavailable',
		);
	});

	it('preserves cancellations, ApiError instances and coded errors', () => {
		const abort = new DOMException('Aborted', 'AbortError');
		assert.throws(() => throwTransportError(abort), (error: unknown) => error === abort);

		const apiError = new ApiError('Invalid JSON response', 200, 'INVALID_JSON');
		assert.throws(
			() => throwTransportError(apiError),
			(error: unknown) => error === apiError,
		);

		const coded = Object.assign(new Error('denied'), {
			status: 403,
			code: 'FORBIDDEN',
		});
		assert.throws(
			() => throwTransportError(coded),
			(error: unknown) =>
				error instanceof ApiError &&
				error.status === 403 &&
				error.code === 'FORBIDDEN',
		);
	});
});

describe('toCodedApiError', () => {
	it('keeps backend codes and supplies a fallback code otherwise', () => {
		const coded = new ApiError('missing', 404, 'NOT_FOUND');
		assert.equal(toCodedApiError(coded, 'fallback', 'STREAM_CONNECTION_ERROR'), coded);

		const fallback = toCodedApiError(
			new TypeError('Failed to fetch'),
			'stream failed',
			'STREAM_CONNECTION_ERROR',
		);
		assert.equal(fallback.status, 0);
		assert.equal(fallback.code, 'STREAM_CONNECTION_ERROR');
		assert.equal(fallback.message, 'Failed to fetch');
	});
});

describe('call', () => {
	it('returns data on success and throws ApiError on failure', async () => {
		const ok = await call<{ id: number }>(
			Promise.resolve({ data: { id: 7 }, response: new Response('{}') }),
		);
		assert.deepEqual(ok, { id: 7 });

		await assert.rejects(
			call(
				Promise.resolve({
					error: { error: { code: 'QUERY_ERROR', message: 'bad syntax' } },
					response: new Response('{}', { status: 400 }),
				}),
			),
			(error: unknown) => {
				assert.ok(error instanceof ApiError);
				assert.equal(error.status, 400);
				assert.equal(error.code, 'QUERY_ERROR');
				assert.equal(error.message, 'bad syntax');
				return true;
			},
		);
	});

	it('notifies dead sessions only for auth failures', async () => {
		const dead: Array<[number, string | undefined]> = [];
		const hook = (status: number, code?: string) => dead.push([status, code]);

		await call(
			Promise.resolve({
				error: { error: { code: 'password_change_required', message: 'rotate' } },
				response: new Response('{}', { status: 403 }),
			}),
			hook,
		).catch(() => undefined);
		assert.equal(dead.length, 0);

		await call(
			Promise.resolve({
				error: { error: { code: 'unauthenticated', message: 'login' } },
				response: new Response('{}', { status: 403 }),
			}),
			hook,
		).catch(() => undefined);
		assert.deepEqual(dead, [[403, 'unauthenticated']]);
	});
});

describe('unwrap', () => {
	it('preserves null data and rejects failed envelopes', () => {
		assert.equal(unwrap({ success: true, data: null }), null);
		assert.equal(unwrap({ success: true, data: 0 }), 0);
		assert.throws(
			() =>
				unwrap({
					success: false,
					error: { code: 'BAD_REQUEST', message: 'invalid' },
				}),
			(error: unknown) => {
				assert.ok(error instanceof ApiError);
				assert.equal(error.code, 'BAD_REQUEST');
				assert.equal(error.message, 'invalid');
				return true;
			},
		);
		assert.throws(
			() => unwrap({ success: true }),
			(error: unknown) =>
				error instanceof ApiError && error.code === 'MISSING_DATA',
		);
	});
});

describe('createRawFetch', () => {
	function setup(
		transport: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>,
		options: { sessionId?: string | null; sessionDead?: (status: number, code?: string) => void } = {},
	) {
		return createRawFetch({
			baseUrl: 'http://api.test',
			transport,
			getSessionId: () => options.sessionId ?? null,
			onSessionDead: options.sessionDead,
		});
	}

	it('attaches the session header and returns 2xx responses', async () => {
		const seen: { headers: Headers | null } = { headers: null };
		const raw = setup(async (_input, init) => {
			seen.headers = new Headers(init?.headers);
			return new Response('ok', { status: 200 });
		}, { sessionId: '42' });
		const response = await raw('/v1/ping');
		assert.equal(response.status, 200);
		assert.equal(seen.headers?.get('X-Session-ID'), '42');
	});

	it('wraps network errors but lets aborts pass through', async () => {
		const failing = setup(async () => {
			throw new TypeError('Failed to fetch');
		});
		await assert.rejects(failing('/v1/query/stream'), (error: unknown) => {
			assert.ok(error instanceof ApiError);
			assert.equal(error.status, 0);
			assert.equal(error.code, 'NETWORK_ERROR');
			assert.equal(error.message, 'Failed to fetch');
			return true;
		});

		const abort = new DOMException('Aborted', 'AbortError');
		assert.equal(isAbortError(abort), true);
		const aborting = setup(async () => {
			throw abort;
		});
		await assert.rejects(aborting('/v1/query/stream'), (error: unknown) =>
			error === abort,
		);
	});

	it('normalizes non-2xx bodies and reports dead sessions', async () => {
		const dead: number[] = [];
		const raw = setup(
			async () =>
				new Response(
					JSON.stringify({ error: { code: 'unauthenticated', message: 'login' } }),
					{ status: 401, headers: { 'content-type': 'application/json' } },
				),
			{ sessionDead: (status) => dead.push(status) },
		);
		await assert.rejects(raw('/v1/import'), (error: unknown) => {
			assert.ok(error instanceof ApiError);
			assert.equal(error.status, 401);
			assert.equal(error.code, 'unauthenticated');
			assert.equal(error.message, 'login');
			return true;
		});
		assert.deepEqual(dead, [401]);
	});
});

describe('readFailure', () => {
	it('falls back to truncated text for non-JSON error bodies', async () => {
		const info = await readFailure(new Response('x'.repeat(400), { status: 500 }));
		assert.equal(info.message.length, 300);
	});
});

describe('coded error preservation', () => {
	it('keeps status and code when supplying a fallback code', () => {
		const source = new ApiError('query rejected', 409, 'WRITE_CONFLICT');
		const failure = toCodedApiError(source, 'stream failed', 'STREAM_INTERRUPTED');
		assert.equal(failure, source);
		assert.equal(failure.status, 409);
		assert.equal(failure.code, 'WRITE_CONFLICT');

		const fallback = toCodedApiError(new Error('broken'), 'stream failed', 'STREAM_INTERRUPTED');
		assert.equal(fallback.status, 0);
		assert.equal(fallback.code, 'STREAM_INTERRUPTED');
	});

	it('distinguishes locked accounts from password rotation requirements', async () => {
		const dead: Array<[number, string | undefined]> = [];
		const raw = createRawFetch({
			baseUrl: 'http://api.test',
			transport: async () =>
				new Response(
					JSON.stringify({ error: { code: 'account_locked', message: 'locked' } }),
					{ status: 403 },
				),
			getSessionId: () => null,
			onSessionDead: (status, code) => dead.push([status, code]),
		});
		await assert.rejects(raw('/v1/query'), (error: unknown) => {
			assert.ok(error instanceof ApiError);
			assert.equal(error.status, 403);
			assert.equal(error.code, 'account_locked');
			return true;
		});
		assert.deepEqual(dead, [[403, 'account_locked']]);

		const password = createRawFetch({
			baseUrl: 'http://api.test',
			transport: async () =>
				new Response(
					JSON.stringify({
						error: { code: 'password_change_required', message: 'rotate' },
					}),
					{ status: 403 },
				),
			getSessionId: () => null,
			onSessionDead: (status, code) => dead.push([status, code]),
		});
		await assert.rejects(password('/v1/query'), (error: unknown) => {
			assert.ok(error instanceof ApiError);
			assert.equal(error.code, 'password_change_required');
			return true;
		});
		assert.equal(dead.length, 1);
	});
});
