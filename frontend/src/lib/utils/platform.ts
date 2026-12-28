/**
 * Platform helpers for shortcut hints. The UI should display the modifier that
 * matches the keyboard actually used by the browser, not a hardcoded string.
 */

export function isMacLike(platform?: string): boolean {
	const value = platform ?? readPlatform();
	return /Mac|iPhone|iPad|iPod/i.test(value);
}

/** Display label for the primary shortcut modifier. */
export function modifierLabel(platform?: string): string {
	return isMacLike(platform) ? '⌘' : 'Ctrl';
}

function readPlatform(): string {
	if (typeof navigator === 'undefined') return '';
	return navigator.platform || navigator.userAgent || '';
}
