/**
 * Client-side column sorting for the shared data table.
 *
 * The table itself stays presentational: callers own the sort state and sort
 * the rows they hand in. These helpers keep the toggle cycle, value comparison
 * and stable ordering identical across every list page.
 */
export type SortDirection = 'asc' | 'desc';

export interface SortState {
	key: string;
	direction: SortDirection;
}

/** Cycle a column: absent becomes ascending, same column flips, new column resets. */
export function toggleSort(current: SortState | null, key: string): SortState {
	if (!current || current.key !== key) return { key, direction: 'asc' };
	return {
		key,
		direction: current.direction === 'asc' ? 'desc' : 'asc',
	};
}

function isEmpty(value: unknown): boolean {
	return value === null || value === undefined || value === '';
}

function asNumber(value: unknown): number | null {
	if (typeof value === 'number') return Number.isFinite(value) ? value : null;
	if (typeof value === 'string' && value.trim() !== '') {
		const parsed = Number(value);
		return Number.isFinite(parsed) ? parsed : null;
	}
	return null;
}

/** Compare two cell values; empty values sort first so callers can pin them last. */
export function compareSortValues(a: unknown, b: unknown): number {
	const leftEmpty = isEmpty(a);
	const rightEmpty = isEmpty(b);
	if (leftEmpty && rightEmpty) return 0;
	if (leftEmpty) return -1;
	if (rightEmpty) return 1;

	const leftNumber = asNumber(a);
	const rightNumber = asNumber(b);
	if (leftNumber !== null && rightNumber !== null) {
		return leftNumber - rightNumber;
	}
	return String(a).localeCompare(String(b), undefined, {
		numeric: true,
		sensitivity: 'base',
	});
}

/**
 * Order a copy of the rows by one column. Empty cells stay at the end in both
 * directions so flipping a column never hides populated rows below blanks.
 */
export function sortRows<T>(
	rows: T[],
	sort: SortState | null,
	valueOf: (row: T, key: string) => unknown,
): T[] {
	if (!sort) return rows;
	const direction = sort.direction === 'asc' ? 1 : -1;
	return [...rows].sort((left, right) => {
		const leftValue = valueOf(left, sort.key);
		const rightValue = valueOf(right, sort.key);
		const leftEmpty = isEmpty(leftValue);
		const rightEmpty = isEmpty(rightValue);
		if (leftEmpty !== rightEmpty) return leftEmpty ? 1 : -1;
		return compareSortValues(leftValue, rightValue) * direction;
	});
}
