import test from 'node:test';
import assert from 'node:assert/strict';
import { pageCountOf, pageSlice } from './pagination.ts';

test('an empty list still reports one page', () => {
	const slice = pageSlice([], 1, 20);
	assert.deepEqual(slice.rows, []);
	assert.equal(slice.total, 0);
	assert.equal(slice.pageCount, 1);
	assert.equal(slice.page, 1);
	assert.equal(pageCountOf(0, 20), 1);
});

test('an exact multiple does not add a trailing empty page', () => {
	assert.equal(pageCountOf(40, 20), 2);
	const slice = pageSlice(Array.from({ length: 40 }, (_, i) => i), 2, 20);
	assert.equal(slice.pageCount, 2);
	assert.deepEqual(slice.rows, Array.from({ length: 20 }, (_, i) => i + 20));
});

test('a requested page past the end clamps to the last page', () => {
	const rows = Array.from({ length: 25 }, (_, i) => i);
	const slice = pageSlice(rows, 99, 20);
	assert.equal(slice.page, 2);
	assert.deepEqual(slice.rows, [20, 21, 22, 23, 24]);
});

test('a requested page below one clamps to the first page', () => {
	const slice = pageSlice([1, 2, 3], 0, 20);
	assert.equal(slice.page, 1);
	assert.deepEqual(slice.rows, [1, 2, 3]);
});

test('changing the page size re-slices the same rows', () => {
	const rows = Array.from({ length: 30 }, (_, i) => i);
	const small = pageSlice(rows, 2, 10);
	const large = pageSlice(rows, 2, 50);
	assert.deepEqual(small.rows, Array.from({ length: 10 }, (_, i) => i + 10));
	assert.equal(large.pageCount, 1);
	assert.equal(large.page, 1);
	assert.equal(large.rows.length, 30);
});
