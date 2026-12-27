/**
 * Monitoring statistics live stream.
 *
 * Consumes `GET /v1/statistics/stream` (SSE) so the monitoring page can
 * update its overview snapshot in near-real-time instead of waiting for
 * the 10s polling refresh. The store falls back to polling whenever this
 * stream cannot connect or breaks, so the page degrades gracefully.
 *
 * The transport comes from the API client (`rawFetch`), so preview mode serves
 * synthesized snapshots through the same SSE parser as a live backend.
 */

import {
	ApiError,
	isAbortError,
	rawFetch,
	toCodedApiError,
} from '$lib/api/client';
import type { OverviewResponse } from '$services/statistics';
import { parseJsonTolerant } from '$utils/sseParser';
import { SseFrameReader, type SseFrame } from '$utils/sseFrames';

export type MonitoringStreamStatus =
	'off' | 'connecting' | 'live' | 'unavailable' | 'stopped';

export interface MonitoringStreamOutcome {
	/** True when the caller aborted the stream. */
	cancelled: boolean;
	/** Number of snapshot events consumed. */
	snapshots: number;
	/** Fatal error message when the stream could not be sustained. */
	streamError: ApiError | null;
}

export interface MonitoringStreamOptions {
	intervalMs?: number;
	signal?: AbortSignal;
	onSnapshot: (overview: OverviewResponse) => void;
	onStatus?: (status: MonitoringStreamStatus) => void;
	/** Transient per-snapshot collection failures surfaced by the server. */
	onErrorEvent?: (message: string) => void;
}

const DEFAULT_INTERVAL_MS = 2000;

/** Consume the statistics SSE stream until aborted or broken. */
export async function streamMonitoring(
	options: MonitoringStreamOptions,
): Promise<MonitoringStreamOutcome> {
	const intervalMs = Math.max(
		500,
		Math.min(options.intervalMs ?? DEFAULT_INTERVAL_MS, 30000),
	);
	options.onStatus?.('connecting');
	return streamSnapshots(options, intervalMs);
}

async function streamSnapshots(
	options: MonitoringStreamOptions,
	intervalMs: number,
): Promise<MonitoringStreamOutcome> {
	const { signal, onSnapshot, onStatus, onErrorEvent } = options;
	let snapshots = 0;
	try {
		const response = await rawFetch(
			`/v1/statistics/stream?interval_ms=${intervalMs}`,
			{
				headers: { Accept: 'text/event-stream' },
				signal,
			},
		);
		if (!response.body) {
			return {
				cancelled: false,
				snapshots,
				streamError: new ApiError(
					'statistics stream unavailable',
					0,
					'STREAM_UNAVAILABLE',
				),
			};
		}
		const reader = response.body.getReader();
		const decoder = new TextDecoder();
		const frameReader = new SseFrameReader();
		onStatus?.('live');
		const consumeFrames = (frames: SseFrame[]) => {
			for (const frame of frames) {
				if (frame.event === 'snapshot') {
					const parsed = parseJsonTolerant(frame.data);
					if (parsed && typeof parsed === 'object') {
						onSnapshot(parsed as unknown as OverviewResponse);
						snapshots += 1;
					}
				} else if (frame.event === 'error') {
					const parsed = parseJsonTolerant(frame.data) as {
						message?: unknown;
					} | null;
					onErrorEvent?.(
						typeof parsed?.message === 'string'
							? parsed.message
							: 'snapshot collection failed',
					);
				}
			}
		};
		for (;;) {
			const { done, value } = await reader.read();
			if (done) break;
			consumeFrames(frameReader.feed(decoder.decode(value, { stream: true })));
		}
		consumeFrames(frameReader.flush());
		return { cancelled: false, snapshots, streamError: null };
	} catch (error) {
		if (isAbortError(error) || signal?.aborted) {
			return { cancelled: true, snapshots, streamError: null };
		}
		return {
			cancelled: false,
			snapshots,
			streamError: toCodedApiError(
				error,
				'statistics stream failed',
				'STREAM_CONNECTION_ERROR',
			),
		};
	} finally {
		onStatus?.('stopped');
	}
}
