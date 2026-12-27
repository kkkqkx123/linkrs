/**
 * Single entry point for reporting unexpected failures to the user.
 * Keeps the localized title in the notification store and caps the raw
 * backend detail appended as the toast description.
 */

import { type MessageKey } from '$i18n';
import { ApiError, isAbortError, isSessionDead } from '$lib/api/errorCore';
import { notificationStore } from '$stores/notification';

export interface ReportErrorOptions {
	description?: string;
	silent?: boolean;
	maxLength?: number;
}

const DEDUP_WINDOW_MS = 1000;
const recentReports = new Map<string, number>();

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

/** Show one localized toast for an error, suppressing repeats and cancellations. */
export function reportError(
	error: unknown,
	key: MessageKey = 'notification.requestFailed',
	options: ReportErrorOptions = {},
): void {
	const { description, silent = false, maxLength = 300 } = options;
	if (silent || isAbortError(error)) return;
	if (error instanceof ApiError && isSessionDead(error.status, error.code))
		return;

	const code =
		error instanceof ApiError
			? (error.code ?? `HTTP_${error.status}`)
			: undefined;
	const now = Date.now();
	const dedupKey = `${key}:${code ?? ''}`;
	const last = recentReports.get(dedupKey);
	if (last !== undefined && now - last < DEDUP_WINDOW_MS) return;
	recentReports.set(dedupKey, now);
	if (recentReports.size > 100) {
		for (const [entry, timestamp] of recentReports) {
			if (now - timestamp >= DEDUP_WINDOW_MS) recentReports.delete(entry);
		}
	}

	notificationStore.error(
		key,
		undefined,
		description ?? describeError(error, maxLength),
	);
}
