/**
 * Framework-facing error helpers. Both the real and preview API clients share
 * these implementations so session handling and error normalization stay
 * identical across transports.
 */

import { goto } from '$app/navigation';
import { page } from '$app/state';
import { t } from '$i18n';
import { API_BASE_URL } from '$app/env/public';
import { STORAGE_KEYS } from '$config/constants';
import { storage } from '$utils/storage';
import { clearSessionId } from '$utils/http';
import {
	call as coreCall,
	createRawFetch,
	isAbortError,
	toApiError,
	unwrap as coreUnwrap,
	type Envelope,
} from './errorCore';

export * from './errorCore';

export function handleUnauthorized(): void {
	clearSessionId();
	if (page.url.pathname !== '/login') void goto('/login');
}

/** Await an openapi-fetch call, normalizing transport and backend failures. */
export async function call<T>(
	promise: Promise<{
		data?: unknown;
		error?: unknown;
		response?: Response;
	}>,
): Promise<T> {
	try {
		return await coreCall<T>(promise, handleUnauthorized);
	} catch (error) {
		if (isAbortError(error)) throw error;
		throw toApiError(error);
	}
}

/** Unwrap an envelope payload with a localized fallback message. */
export function unwrap<T>(envelope: Envelope<T>): T {
	return coreUnwrap(envelope, t('errors.requestFailed'));
}

/** Build an authenticated raw transport around a concrete fetch implementation. */
export function rawFetchWithAuth(
	path: string,
	init?: RequestInit,
	transport: (input: RequestInfo | URL, init?: RequestInit) => Promise<Response> = (
		input,
		opts,
	) => fetch(input, opts),
): Promise<Response> {
	return createRawFetch({
		baseUrl: API_BASE_URL,
		transport,
		getSessionId: () => {
			try {
				return storage.get<string>(STORAGE_KEYS.SESSION_ID) ?? null;
			} catch {
				return null;
			}
		},
		onSessionDead: handleUnauthorized,
	})(path, init);
}
