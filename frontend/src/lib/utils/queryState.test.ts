import test from 'node:test';
import assert from 'node:assert/strict';
import { readInt, writeQuery } from './queryState.ts';

test('readInt falls back for absent and malformed values', () => {
	const url = new URL('https://example.test/users?page=3&size=abc');
	assert.equal(readInt(url, 'page', 1), 3);
	assert.equal(readInt(url, 'size', 20), 20);
	assert.equal(readInt(url, 'missing', 7), 7);
	assert.equal(readInt(url, 'page', 1.5), 3);
});

test('writeQuery sets and removes parameters without touching the rest', () => {
	const url = new URL('https://example.test/users?page=2&q=root');
	const next = writeQuery(url, { page: '3', q: null, role: 'Admin' });
	assert.equal(next.searchParams.get('page'), '3');
	assert.equal(next.searchParams.get('q'), null);
	assert.equal(next.searchParams.get('role'), 'Admin');
	assert.equal(url.searchParams.get('page'), '2', 'input URL is not mutated');
});
