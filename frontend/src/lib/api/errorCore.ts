/**
 * Framework-independent error primitives shared by the real and preview API
 * clients. Only relative imports are used so the core can be exercised by the
 * node:test suite without Vite path aliases.
 */

export interface ApiErrorOptions {
	cause?: unknown;
}

/** Normalized failure carrying the transport status and backend error code. */
export class ApiError extends Error {
	status: number;
	code?: string;
	override cause?: unknown;

	constructor(
		message: string,
		status: number,
		code?: string,
		options?: ApiErrorOptions,
	) {
		super(message);
		this.name = 'ApiError';
		this.status = status;
		this.code = code;
		if (options && 'cause' in options) this.cause = options.cause;
	}
}

/** Backend auth codes that invalidate the local session. */
export const SESSION_DEAD_CODES = new Set([
	'unauthenticated',
	'account_locked',
]);

/** Standard `{ success, data, error }` envelope shared by `/api/v1` web endpoints. */
export interface Envelope<T> {
	success: boolean;
	data?: T | null;
	error?: { code: string; message: string } | null;
}

/** Backend failure payload shapes. */
export interface FailureBody {
	error?: { code?: string; message?: string } | string | null;
	message?: string;
	status?: number;
}

export interface FailureInfo {
	message: string;
	code?: string;
}

export interface RawFetchOptions {
	baseUrl: string;
	transport: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response>;
	getSessionId: () => string | null;
	onSessionDead?: (status: number, code?: string) => void;
}

/** True when the backend reports a session that cannot be reused. */
export function isSessionDead(status: number, code?: string): boolean {
	return status === 401 || (status === 403 && SESSION_DEAD_CODES.has(code ?? ''));
}

export function isAbortError(error: unknown): boolean {
	return error instanceof DOMException && error.name === 'AbortError';
}

/** Extract a display message and error code from a backend failure payload. */
export function failureMessage(
	error: unknown,
	status: number,
): FailureInfo {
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

/** Read a non-2xx response body and normalize its failure payload. */
export async function readFailure(response: Response): Promise<FailureInfo> {
	let text = '';
	try {
		text = await response.text();
	} catch {
		/* response body unavailable */
	}
	if (!text.trim()) return { message: `HTTP ${response.status}` };
	try {
		return failureMessage(JSON.parse(text) as unknown, response.status);
	} catch {
		return { message: text.slice(0, 300) };
	}
}

/** Convert any thrown value into an ApiError without losing its code or status. */
export function toApiError(
	error: unknown,
	fallbackMessage = 'Request failed',
): ApiError {
	if (error instanceof ApiError) return error;
	if (error instanceof Error) {
		const record = error as unknown as { status?: unknown; code?: unknown };
		const status = typeof record.status === 'number' ? record.status : 0;
		const code = typeof record.code === 'string' ? record.code : undefined;
		return new ApiError(error.message || fallbackMessage, status, code, {
			cause: error,
		});
	}
	return new ApiError(fallbackMessage, 0, undefined, { cause: error });
}

/**
 * Rethrow a transport failure as ApiError. Cancellations and existing ApiError
 * instances pass through; untyped network failures become NETWORK_ERROR.
 */
export function throwTransportError(
	error: unknown,
	fallbackMessage = 'Network request failed',
): never {
	if (isAbortError(error)) throw error;
	if (error instanceof ApiError) throw error;
	const normalized = toApiError(error, fallbackMessage);
	if (normalized.status === 0 && normalized.code === undefined) {
		throw new ApiError(normalized.message, 0, 'NETWORK_ERROR', {
			cause: error,
		});
	}
	throw normalized;
}

/** Normalize a failure and attach a fallback code when the source has none. */
export function toCodedApiError(
	error: unknown,
	fallbackMessage: string,
	fallbackCode: string,
): ApiError {
	const failure = toApiError(error, fallbackMessage);
	if (failure.code) return failure;
	return new ApiError(failure.message, failure.status, fallbackCode, {
		cause: failure.cause,
	});
}

/**
 * Await an openapi-fetch call: throw ApiError on backend failure, otherwise
 * return the response payload as-is. The optional callback handles dead
 * sessions at the single point where status and code are available.
 */
export async function call<T>(
	promise: Promise<{
		data?: unknown;
		error?: unknown;
		response?: Response;
	}>,
	onSessionDead?: (status: number, code?: string) => void,
): Promise<T> {
	const res = await promise;
	if (res.error !== undefined && res.error !== null) {
		const status = res.response?.status ?? 0;
		const { message, code } = failureMessage(res.error, status);
		if (isSessionDead(status, code)) onSessionDead?.(status, code);
		throw new ApiError(message, status, code);
	}
	return res.data as T;
}

/** Unwrap an envelope payload, throwing ApiError when `success` is false. */
export function unwrap<T>(
	envelope: Envelope<T>,
	fallbackMessage = 'Request failed',
): T {
	if (!envelope.success) {
		throw new ApiError(
			envelope.error?.message ?? fallbackMessage,
			0,
			envelope.error?.code,
		);
	}
	if (envelope.data === undefined) {
		throw new ApiError(fallbackMessage, 0, 'MISSING_DATA');
	}
	// A present `null` payload is a valid envelope value, not a failure.
	return envelope.data as T;
}

/**
 * Build the raw transport for endpoints the typed client cannot model: SSE
 * streams, multipart upload and file download. Network failures and non-2xx
 * responses become ApiError with the original status and code preserved.
 */
export function createRawFetch(options: RawFetchOptions) {
	return async function rawFetch(
		path: string,
		init?: RequestInit,
	): Promise<Response> {
		const headers = new Headers(init?.headers);
		let sessionId: string | null = null;
		try {
			sessionId = options.getSessionId();
		} catch {
			/* storage unavailable */
		}
		if (sessionId && !headers.has('X-Session-ID')) {
			headers.set('X-Session-ID', sessionId);
		}
		let response: Response;
		try {
			response = await options.transport(`${options.baseUrl}${path}`, {
				...init,
				headers,
			});
		} catch (error) {
			if (isAbortError(error)) throw error;
			throw new ApiError(
				error instanceof Error ? error.message : 'Network request failed',
				0,
				'NETWORK_ERROR',
				{ cause: error },
			);
		}
		if (!response.ok) {
			const info = await readFailure(response);
			if (isSessionDead(response.status, info.code)) {
				options.onSessionDead?.(response.status, info.code);
			}
			throw new ApiError(info.message, response.status, info.code);
		}
		return response;
	};
}
