import { isAbortError, rawFetch, toApiError } from '$lib/api/client';
import {
	MigrationSseParser,
	type MigrationProgressEvent,
} from '$utils/migrationEvents';

export type { MigrationProgressEvent };

export interface MigrationStreamOutcome {
	cancelled: boolean;
	finished: boolean;
	eventsReceived: number;
	streamError: string | null;
}

/**
 * Streaming exception: the SSE endpoint streams `text/event-stream` frames,
 * which OpenAPI cannot model, so it uses raw fetch with the session helpers
 * and is not covered by codegen (same rationale as the query stream).
 * Frames are decoded into typed `MigrationProgressEvent` values.
 */
export async function streamMigrationProgress(
	space: string,
	label: string,
	options: {
		isEdge?: boolean;
		signal?: AbortSignal;
		onEvent?: (event: MigrationProgressEvent) => void;
	} = {},
): Promise<MigrationStreamOutcome> {
	const outcome: MigrationStreamOutcome = {
		cancelled: false,
		finished: false,
		eventsReceived: 0,
		streamError: null,
	};
	const query =
		options.isEdge === undefined ? '' : `?is_edge=${options.isEdge}`;
	let response: Response;
	try {
		response = await rawFetch(
			`/v1/migration/stream/${encodeURIComponent(space)}/${encodeURIComponent(label)}${query}`,
			{
				headers: { Accept: 'text/event-stream' },
				signal: options.signal,
			},
		);
	} catch (error) {
		if (isAbortError(error)) {
			outcome.cancelled = true;
			return outcome;
		}
		outcome.streamError = toApiError(
			error,
			'Failed to open migration stream',
		).message;
		return outcome;
	}
	if (!response.body) {
		outcome.streamError = 'Migration stream unavailable';
		return outcome;
	}
	const parser = new MigrationSseParser();
	const reader = response.body.getReader();
	const decoder = new TextDecoder();
	try {
		for (;;) {
			const { done, value } = await reader.read();
			if (done) break;
			for (const event of parser.feed(
				decoder.decode(value, { stream: true }),
			)) {
				outcome.eventsReceived += 1;
				options.onEvent?.(event);
			}
			if (parser.finished) break;
			if (options.signal?.aborted) break;
		}
		for (const event of parser.feed(decoder.decode())) {
			outcome.eventsReceived += 1;
			options.onEvent?.(event);
		}
	} catch (error) {
		if (isAbortError(error) || options.signal?.aborted) {
			outcome.cancelled = true;
			return outcome;
		}
		outcome.streamError = toApiError(
			error,
			'Migration stream interrupted',
		).message;
		return outcome;
	} finally {
		reader.releaseLock();
	}
	outcome.finished = parser.finished;
	return outcome;
}
