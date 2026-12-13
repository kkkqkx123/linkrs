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

import { goto } from '$app/navigation';
import { page } from '$app/state';
import { t } from '$i18n';
import createClient from 'openapi-fetch';
import JSONBigint from 'json-bigint';
import type { paths } from './schema';
import { API_BASE_URL } from '$app/env/public';
import { STORAGE_KEYS } from '$config/constants';
import { storage } from '$utils/storage';
import { clearSessionId } from '$utils/http';

export const BASE_URL = API_BASE_URL;

const JSONBig = JSONBigint({ storeAsString: true });

/** Backend auth failure codes that invalidate the local session. */
const SESSION_DEAD_CODES = new Set(['unauthenticated', 'account_locked']);

function handleUnauthorized() {
	clearSessionId();
	if (page.url.pathname !== '/login') void goto('/login');
}

/** fetch wrapper that parses JSON with json-bigint (large ints stay strings). */
async function bigintFetch(
	input: RequestInfo | URL,
	init?: RequestInit,
): Promise<Response> {
	const response = await fetch(input, init);
	const contentType = response.headers.get('content-type') ?? '';
	if (!contentType.includes('application/json')) return response;
	const text = await response.text();
	let parsed: unknown;
	try {
		parsed = text ? JSONBig.parse(text) : null;
	} catch {
		parsed = text;
	}
	return new Response(JSON.stringify(parsed), {
		status: response.status,
		statusText: response.statusText,
		headers: response.headers,
	});
}

export class ApiError extends Error {
	status: number;
	code?: string;

	constructor(message: string, status: number, code?: string) {
		super(message);
		this.name = 'ApiError';
		this.status = status;
		this.code = code;
	}
}

/** Backend failure payload shapes. */
interface FailureBody {
	error?: { code?: string; message?: string } | string | null;
	message?: string;
	status?: number;
}

function failureMessage(
	error: unknown,
	status: number,
): { message: string; code?: string } {
	if (error && typeof error === 'object') {
		const body = error as FailureBody;
		if (typeof body.error === 'string' && body.error) {
			return { message: body.error };
		}
		if (body.error && typeof body.error === 'object') {
			if (body.error.message)
				return { message: body.error.message, code: body.error.code };
		}
		if (typeof body.message === 'string' && body.message)
			return { message: body.message };
	}
	return { message: `HTTP ${status}` };
}

/**
 * Await an openapi-fetch call: throw ApiError on transport or backend
 * failure, otherwise return the response payload as-is.
 */
export async function call<T>(
	promise: Promise<{
		data?: unknown;
		error?: unknown;
		response?: Response;
	}>,
): Promise<T> {
	const res = await promise;
	if (res.error !== undefined && res.error !== null) {
		const { message, code } = failureMessage(
			res.error,
			res.response?.status ?? 0,
		);
		const status = res.response?.status ?? 0;
		// Drop the local session when the backend reports it dead, but keep
		// it for password_change_required so the user can still rotate it.
		if (
			status === 401 ||
			(status === 403 && SESSION_DEAD_CODES.has(code ?? ''))
		)
			handleUnauthorized();
		throw new ApiError(message, status, code);
	}
	return res.data as T;
}

/** Standard `{ success, data, error }` envelope shared by `/api/v1` web endpoints. */
export interface Envelope<T> {
	success: boolean;
	data?: T | null;
	error?: { code: string; message: string } | null;
}

/** Unwrap an envelope payload, throwing ApiError when `success` is false. */
export function unwrap<T>(envelope: Envelope<T>): T {
	if (
		!envelope.success ||
		envelope.data === undefined ||
		envelope.data === null
	) {
		throw new ApiError(
			envelope.error?.message ?? t('errors.requestFailed'),
			0,
			envelope.error?.code,
		);
	}
	return envelope.data;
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
 * multipart upload and file download. The session header is attached here so
 * services never build auth headers themselves; `Content-Type` stays the
 * caller's responsibility because multipart bodies set their own boundary.
 */
export async function rawFetch(
	path: string,
	init?: RequestInit,
): Promise<Response> {
	const headers = new Headers(init?.headers);
	const sessionId = storage.get<string>(STORAGE_KEYS.SESSION_ID);
	if (sessionId && !headers.has('X-Session-ID')) {
		headers.set('X-Session-ID', sessionId);
	}
	return fetch(`${BASE_URL}${path}`, { ...init, headers });
}
