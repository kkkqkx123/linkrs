/**
 * Single entry point for reporting unexpected failures to the user.
 * Keeps the localized title in the notification store, maps known backend
 * codes to localized descriptions, and caps raw backend details as a fallback.
 */

import { type MessageKey, t } from '$i18n';
import { ApiError, isAbortError, isSessionDead } from '$lib/api/errorCore';
import { notificationStore } from '$stores/notification';

export interface ReportErrorOptions {
	description?: string;
	silent?: boolean;
	maxLength?: number;
}

const DEDUP_WINDOW_MS = 1000;
const recentReports = new Map<string, number>();

const CODE_MESSAGE_KEYS: Record<string, MessageKey> = {
	NETWORK_ERROR: 'errors.code.networkError',
	INVALID_JSON: 'errors.code.invalidJson',
	MISSING_DATA: 'errors.code.missingData',
	NOT_FOUND: 'errors.code.notFound',
	BAD_REQUEST: 'errors.code.badRequest',
	INTERNAL_ERROR: 'errors.code.internalError',
	STORAGE_ERROR: 'errors.code.storageError',
	QUERY_ERROR: 'errors.code.queryError',
	EXECUTION_ERROR: 'errors.code.executionError',
	NO_SESSION: 'errors.code.noSession',
	EMPTY_QUERY: 'errors.code.emptyQuery',
	QUERY_CANCELLED: 'errors.code.queryCancelled',
	MISSING_RESULT: 'errors.code.missingResult',
	NOT_ELIGIBLE: 'errors.code.notEligible',
	INVALID_VALUE: 'errors.code.invalidValue',
	CURSOR_OPEN_FAILED: 'errors.code.cursorOpenFailed',
	CURSOR_FETCH_FAILED: 'errors.code.cursorFetchFailed',
	UNAUTHORIZED: 'errors.code.unauthorized',
	unauthenticated: 'errors.code.unauthenticated',
	account_locked: 'errors.code.accountLocked',
	password_change_required: 'errors.code.passwordChangeRequired',
	STREAM_INTERRUPTED: 'errors.code.streamInterrupted',
	STREAM_CANCELLED: 'errors.code.streamCancelled',
	STREAM_UNAVAILABLE: 'errors.code.streamUnavailable',
	STREAM_CONNECTION_ERROR: 'errors.code.streamConnectionError',
};

const HTTP_STATUS_MESSAGE_KEYS: Record<number, MessageKey> = {
	400: 'errors.code.badRequest',
	401: 'errors.code.unauthorized',
	403: 'errors.code.forbidden',
	404: 'errors.code.notFound',
	409: 'errors.code.conflict',
	500: 'errors.code.internalError',
};

const SUPPRESSED_CODES = new Set(['QUERY_CANCELLED', 'STREAM_CANCELLED']);

/** Return a bounded, human-readable detail string from any thrown value. */
export function describeError(error: unknown, maxLength = 300): string | undefined {
	const message =
		error instanceof Error
			? error.message
			: typeof error === 'string'
				? error
				: '';
	if (!message) return undefined;
	return message.length > maxLength
		? `${message.slice(0, maxLength)}...`
		: message;
}

/** Return a localized description for a known backend or transport code. */
export function describeErrorCode(error: unknown): string | undefined {
	if (!(error instanceof ApiError)) return undefined;
	const key =
		(error.code ? CODE_MESSAGE_KEYS[error.code] : undefined) ??
		HTTP_STATUS_MESSAGE_KEYS[error.status];
	return key ? t(key) : undefined;
}

/** Show one localized toast for an error, suppressing repeats and cancellations. */
export function reportError(
	error: unknown,
	key: MessageKey = 'notification.requestFailed',
	options: ReportErrorOptions = {},
): void {
	const { description, silent = false, maxLength = 300 } = options;
	if (silent || isAbortError(error)) return;
	if (error instanceof ApiError) {
		if (isSessionDead(error.status, error.code)) return;
		if (error.code === 'password_change_required') return;
		if (error.code && SUPPRESSED_CODES.has(error.code)) return;
	}

	const localized = describeErrorCode(error);
	const detail =
		description ?? localized ?? describeError(error, maxLength);
	const code =
		error instanceof ApiError
			? (error.code ?? `HTTP_${error.status}`)
			: undefined;
	const now = Date.now();
	const dedupKey = `${key}:${code ?? ''}:${detail ?? ''}`;
	const last = recentReports.get(dedupKey);
	if (last !== undefined && now - last < DEDUP_WINDOW_MS) return;
	recentReports.set(dedupKey, now);
	if (recentReports.size > 100) {
		for (const [entry, timestamp] of recentReports) {
			if (now - timestamp >= DEDUP_WINDOW_MS) recentReports.delete(entry);
		}
	}

	notificationStore.error(key, undefined, detail);
}
