/**
 * Session storage helpers for API access.
 *
 * Both transports read the session from here: the typed JSON client attaches
 * `X-Session-ID` per request, and the API client's `rawFetch` does the same for
 * SSE streams and file transfer. Components only need `resolveSessionId` when a
 * request body must carry the numeric id.
 */

import { STORAGE_KEYS } from '$config/constants';
import { storage } from '$utils/storage';

/** Session id persistence via the unified storage helpers. */
function getStoredSessionId(): string | null {
	return storage.get<string>(STORAGE_KEYS.SESSION_ID);
}

function setStoredSessionId(id: string): void {
	storage.set(STORAGE_KEYS.SESSION_ID, id);
}

function clearStoredSessionId(): void {
	storage.remove(STORAGE_KEYS.SESSION_ID);
	try {
		// Drop the pre-unification raw entry as well.
		localStorage.removeItem(STORAGE_KEYS.SESSION_ID);
	} catch {
		/* storage unavailable */
	}
}

/** Numeric session id for request bodies; undefined when not logged in. */
export function resolveSessionId(explicit?: number): number | undefined {
	if (explicit !== undefined) return explicit;
	const stored = getStoredSessionId();
	if (!stored) return undefined;
	const parsed = Number(stored);
	return Number.isFinite(parsed) ? parsed : undefined;
}

/** Persist the session id after login; shared with stream/connection. */
export function storeSessionId(sessionId: string | number): void {
	setStoredSessionId(String(sessionId));
}

/** Drop the stored session id (logout, expired, unauthorized). */
export function clearSessionId(): void {
	clearStoredSessionId();
}
