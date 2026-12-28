import test from 'node:test';
import assert from 'node:assert/strict';
import { isMacLike, modifierLabel } from './platform.ts';

test('detects macOS platforms', () => {
	assert.equal(isMacLike('MacIntel'), true);
	assert.equal(isMacLike('iPhone'), true);
	assert.equal(isMacLike('Win32'), false);
});

test('returns platform specific modifier label', () => {
	assert.equal(modifierLabel('MacIntel'), '⌘');
	assert.equal(modifierLabel('Linux x86_64'), 'Ctrl');
});
