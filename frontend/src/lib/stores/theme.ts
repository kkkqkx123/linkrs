import { get, writable } from 'svelte/store';
import { storage } from '$utils/storage';

export type Theme = 'light' | 'dark';
export type ThemeMode = Theme | 'system';

const STORAGE_KEY = 'appearance.theme';
const media =
	typeof window !== 'undefined'
		? window.matchMedia('(prefers-color-scheme: dark)')
		: null;

function readMode(): ThemeMode {
	const saved = storage.get<unknown>(STORAGE_KEY);
	if (saved === 'dark' || saved === 'light' || saved === 'system') {
		return saved;
	}
	return 'system';
}

function resolveMode(mode: ThemeMode): Theme {
	if (mode === 'system') return media?.matches ? 'dark' : 'light';
	return mode;
}

/** User preference: explicit light/dark or follow the operating system. */
export const themeMode = writable<ThemeMode>(readMode());

/** Resolved theme applied to the document. */
export const theme = writable<Theme>(resolveMode(get(themeMode)));

themeMode.subscribe((mode) => {
	storage.set(STORAGE_KEY, mode);
	theme.set(resolveMode(mode));
});

media?.addEventListener('change', (event) => {
	if (get(themeMode) === 'system') {
		theme.set(event.matches ? 'dark' : 'light');
	}
});

export function setThemeMode(mode: ThemeMode): void {
	themeMode.set(mode);
}

export function setTheme(next: Theme): void {
	setThemeMode(next);
}

export function toggleTheme(): void {
	setThemeMode(get(theme) === 'light' ? 'dark' : 'light');
}
