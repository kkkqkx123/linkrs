import { writable, get } from 'svelte/store';
import { storage } from '$utils/storage';

export type Density = 'comfortable' | 'dense';

const KEY = 'appearance.density';

interface StoredDensity {
	density: Density;
	userSet: boolean;
}

function load(): StoredDensity {
	const fallback = { density: 'comfortable' as Density, userSet: false };
	const parsed = storage.get<{ density?: unknown }>(KEY);
	if (!parsed) return fallback;
	if (parsed.density === 'dense' || parsed.density === 'comfortable') {
		return { density: parsed.density, userSet: true };
	}
	return fallback;
}

const stored = load();

/** UI density: comfortable (default) or dense (compact tables/controls). */
export const density = writable<Density>(stored.density);

let userSet = stored.userSet;

density.subscribe((d) => {
	if (typeof document !== 'undefined') {
		document.documentElement.dataset.density = d;
	}
});

/** Persisted user choice. */
export function setDensity(d: Density): void {
	userSet = true;
	density.set(d);
	storage.set(KEY, { density: d });
}

export function toggleDensity(): void {
	setDensity(get(density) === 'dense' ? 'comfortable' : 'dense');
}

/**
 * Route default: ops-heavy pages start dense until the user picks a
 * density manually.
 */
export function applyRouteDensity(path: string): void {
	if (userSet) return;
	const defaultDense =
		path.startsWith('/monitoring') || path.startsWith('/sessions');
	density.set(defaultDense ? 'dense' : 'comfortable');
}

/** Command palette visibility, driven by Ctrl/Cmd+K and the header button. */
export const commandPaletteOpen = writable(false);

export function openCommandPalette(): void {
	commandPaletteOpen.set(true);
}

export function closeCommandPalette(): void {
	commandPaletteOpen.set(false);
}

/* Breakpoint that separates the desktop shell from the narrow-window shell.
   It matches Tailwind's `lg`, so the CSS and the store never disagree. */
const WIDE_LAYOUT = '(min-width: 1024px)';

function isWideLayout(): boolean {
	return (
		typeof window !== 'undefined' && window.matchMedia(WIDE_LAYOUT).matches
	);
}

/**
 * Sidebar rail state. Below `lg` the rail drops to icons only so the content
 * area keeps a usable width; above it the rail follows the draggable width.
 */
export const sidebarCollapsed = writable(!isWideLayout());

export function toggleSidebar(): void {
	sidebarCollapsed.update((collapsed) => !collapsed);
}

if (typeof window !== 'undefined') {
	window.matchMedia(WIDE_LAYOUT).addEventListener('change', (event) => {
		sidebarCollapsed.set(!event.matches);
	});
}

/** Keyboard shortcut help dialog, toggled from the palette or the `?` key. */
export const shortcutHelpOpen = writable(false);

export function openShortcutHelp(): void {
	shortcutHelpOpen.set(true);
}

export function closeShortcutHelp(): void {
	shortcutHelpOpen.set(false);
}

export function toggleShortcutHelp(): void {
	shortcutHelpOpen.update((open) => !open);
}
