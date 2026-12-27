/**
 * Typed API client built on openapi-fetch.
 * Paths, methods, params and bodies are checked against the generated
 * OpenAPI contract (schema.d.ts).
 *
 * Response parsing preserves the previous json-bigint behavior (large
 * integers arrive as strings) via a custom fetch wrapper. The
 * `X-Session-ID` header is attached per request from localStorage.
 *
 * This is the real (network-backed) implementation. The preview-mode
 * implementation lives in `client.preview.ts` and is selected by Vite alias.
 */

import createClient from 'openapi-fetch';
import JSONBigint from 'json-bigint';
import type { paths } from './schema';
import { API_BASE_URL } from '$app/env/public';
import { STORAGE_KEYS } from '$config/constants';
import { storage } from '$utils/storage';
import { ApiError, rawFetchWithAuth, throwTransportError } from './errors';

export * from './errors';

export const BASE_URL = API_BASE_URL;

const JSONBig = JSONBigint({ storeAsString: true });

/** fetch wrapper that parses JSON with json-bigint (large ints stay strings). */
async function bigintFetch(
	input: RequestInfo | URL,
	init?: RequestInit,
): Promise<Response> {
	let response: Response;
	try {
		response = await fetch(input, init);
	} catch (error) {
		throwTransportError(error);
	}
	const contentType = response.headers.get('content-type') ?? '';
	if (!contentType.includes('application/json')) return response;
	const text = await response.text();
	let parsed: unknown;
	try {
		parsed = text ? JSONBig.parse(text) : null;
	} catch {
		throw new ApiError('Invalid JSON response', response.status, 'INVALID_JSON');
	}
	return new Response(JSON.stringify(parsed), {
		status: response.status,
		statusText: response.statusText,
		headers: response.headers,
	});
}

const networkClient = createClient<paths>({
	baseUrl: BASE_URL,
	headers: { 'Content-Type': 'application/json' },
	fetch: bigintFetch,
});

/** Attach `X-Session-ID` on every request. */
networkClient.use({
	async onRequest({ request }) {
		try {
			const sessionId = storage.get<string>(STORAGE_KEYS.SESSION_ID);
			if (sessionId) request.headers.set('X-Session-ID', sessionId);
		} catch {
			/* storage unavailable */
		}
		return request;
	},
});

export const client = networkClient;

/**
 * Transport for responses the typed client cannot model: SSE streams,
 * multipart upload and file download. The session header, dead-session
 * handling and non-2xx error normalization are shared with preview mode.
 */
export function rawFetch(
	path: string,
	init?: RequestInit,
): Promise<Response> {
	return rawFetchWithAuth(path, init);
}
