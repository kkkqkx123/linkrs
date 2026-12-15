/**
 * URL query helpers for list state.
 *
 * List pages keep page, page size and filters in the address bar so a refresh
 * or a shared link restores the same view. These helpers stay pure: callers
 * pass the current `URL` (or SvelteKit's read-only page URL) and decide when to
 * navigate.
 */

/** The read side of a URL; `$app/state`'s `page.url` narrows to this shape. */
export interface ReadableUrl {
	href: string;
	searchParams: { get: (name: string) => string | null };
}

/** Read an integer parameter, falling back when it is absent or malformed. */
export function readInt(url: ReadableUrl, key: string, fallback: number): number {
	const raw = url.searchParams.get(key);
	if (raw === null || raw === '') return fallback;
	const parsed = Number(raw);
	return Number.isInteger(parsed) ? parsed : fallback;
}

/**
 * Apply a patch to the query string. `null` (or an empty string) removes the
 * parameter, so the address bar only carries state that differs from default.
 */
export function writeQuery(
	url: ReadableUrl,
	patch: Record<string, string | null>,
): URL {
	const next = new URL(url.href);
	for (const [key, value] of Object.entries(patch)) {
		if (value === null || value === '') next.searchParams.delete(key);
		else next.searchParams.set(key, value);
	}
	return next;
}
