import test from 'node:test';
import assert from 'node:assert/strict';
import { compareSortValues, sortRows, toggleSort } from './tableSort.ts';

test('toggleSort starts ascending then flips on the same column', () => {
	assert.deepEqual(toggleSort(null, 'name'), { key: 'name', direction: 'asc' });
	assert.deepEqual(toggleSort({ key: 'name', direction: 'asc' }, 'name'), {
		key: 'name',
		direction: 'desc',
	});
	assert.deepEqual(toggleSort({ key: 'name', direction: 'desc' }, 'name'), {
		key: 'name',
		direction: 'asc',
	});
});

test('toggleSort resets direction when the column changes', () => {
	assert.deepEqual(toggleSort({ key: 'name', direction: 'desc' }, 'role'), {
		key: 'role',
		direction: 'asc',
	});
});

test('compareSortValues orders numbers numerically and strings case-insensitively', () => {
	assert.ok(compareSortValues(2, 10) < 0);
	assert.ok(compareSortValues('2', '10') < 0);
	assert.ok(compareSortValues('alice', 'Bob') < 0);
});

test('sortRows leaves the input array untouched', () => {
	const rows = [{ name: 'b' }, { name: 'a' }];
	const sorted = sortRows(rows, { key: 'name', direction: 'asc' }, (row, key) =>
		(row as Record<string, unknown>)[key],
	);
	assert.deepEqual(
		sorted.map((row) => row.name),
		['a', 'b'],
	);
	assert.deepEqual(
		rows.map((row) => row.name),
		['b', 'a'],
	);
});

test('sortRows pins empty cells to the end in both directions', () => {
	const rows = [
		{ label: 'b' },
		{ label: '' },
		{ label: 'a' },
		{ label: null },
	];
	const accessor = (row: { label: string | null }, key: string) =>
		(row as unknown as Record<string, unknown>)[key];
	const ascending = sortRows(rows, { key: 'label', direction: 'asc' }, accessor);
	assert.deepEqual(
		ascending.map((row) => row.label),
		['a', 'b', '', null],
	);
	const descending = sortRows(
		rows,
		{ key: 'label', direction: 'desc' },
		accessor,
	);
	assert.deepEqual(
		descending.map((row) => row.label),
		['b', 'a', '', null],
	);
});

test('sortRows without a sort state returns the original order', () => {
	const rows = [3, 1, 2];
	assert.deepEqual(sortRows(rows, null, (row) => row), [3, 1, 2]);
});
