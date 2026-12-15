/**
 * Pure paging helpers shared by the paginated list views.
 *
 * The server track reports `total` and already returns one page, so it only
 * needs the clamp for display; the client track holds every row and slices the
 * window here. Both tracks therefore render the same footer and page bounds.
 */
export interface PageSlice<T> {
	rows: T[];
	page: number;
	pageCount: number;
	total: number;
}

/** Number of pages; never below 1 so an empty list still renders "1 / 1". */
export function pageCountOf(total: number, pageSize: number): number {
	const size = Math.max(1, Math.floor(pageSize));
	return Math.max(1, Math.ceil(Math.max(0, total) / size));
}

/** Clamp the requested page into range and slice the page window. */
export function pageSlice<T>(
	rows: T[],
	page: number,
	pageSize: number,
): PageSlice<T> {
	const size = Math.max(1, Math.floor(pageSize));
	const total = rows.length;
	const pageCount = pageCountOf(total, size);
	const requested = Number.isFinite(page) ? Math.floor(page) : 1;
	const current = Math.min(Math.max(1, requested), pageCount);
	const start = (current - 1) * size;
	return { rows: rows.slice(start, start + size), page: current, pageCount, total };
}
