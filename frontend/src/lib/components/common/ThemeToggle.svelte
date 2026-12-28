<script lang="ts">
	import { fromStore } from 'svelte/store';
	import { t, type MessageKey } from '$i18n';
	import { theme, themeMode, setThemeMode, type ThemeMode } from '$stores/theme';

	const themeState = fromStore(theme);
	const modeState = fromStore(themeMode);

	let open = $state(false);
	let root: HTMLDivElement | null = null;

	const options: Array<{ mode: ThemeMode; label: MessageKey }> = [
		{ mode: 'light', label: 'theme.light' },
		{ mode: 'dark', label: 'theme.dark' },
		{ mode: 'system', label: 'theme.system' },
	];

	function currentLabel(): string {
		const option = options.find((entry) => entry.mode === modeState.current);
		return t(option?.label ?? 'theme.system');
	}

	function closeOnOutside(event: PointerEvent) {
		if (open && !root?.contains(event.target as Node)) open = false;
	}

	function closeOnKey(event: KeyboardEvent) {
		if (open && event.key === 'Escape') open = false;
	}
</script>

<svelte:window onpointerdown={closeOnOutside} onkeydown={closeOnKey} />

<div class="relative" bind:this={root}>
	<button
		type="button"
		class="ui-icon-btn relative"
		onclick={() => (open = !open)}
		aria-label={t('theme.toggle')}
		aria-haspopup="menu"
		aria-expanded={open}
		title="{t('theme.toggle')}: {currentLabel()}"
	>
		<!-- Sun icon -->
		<svg
			class="w-4 h-4 absolute transition-all duration-300 {themeState.current ===
			'light'
				? 'rotate-0 scale-100 opacity-100'
				: 'rotate-90 scale-0 opacity-0'}"
			xmlns="http://www.w3.org/2000/svg"
			viewBox="0 0 24 24"
			fill="none"
			stroke="currentColor"
			stroke-width="2"
		>
			<circle cx="12" cy="12" r="5" />
			<line x1="12" y1="1" x2="12" y2="3" /><line
				x1="12"
				y1="21"
				x2="12"
				y2="23"
			/>
			<line x1="4.22" y1="4.22" x2="5.64" y2="5.64" /><line
				x1="18.36"
				y1="18.36"
				x2="19.78"
				y2="19.78"
			/>
			<line x1="1" y1="12" x2="3" y2="12" /><line
				x1="21"
				y1="12"
				x2="23"
				y2="12"
			/>
			<line x1="4.22" y1="19.78" x2="5.64" y2="18.36" /><line
				x1="18.36"
				y1="5.64"
				x2="19.78"
				y2="4.22"
			/>
		</svg>
		<!-- Moon icon -->
		<svg
			class="w-4 h-4 absolute transition-all duration-300 {themeState.current ===
			'dark'
				? 'rotate-0 scale-100 opacity-100'
				: '-rotate-90 scale-0 opacity-0'}"
			xmlns="http://www.w3.org/2000/svg"
			viewBox="0 0 24 24"
			fill="none"
			stroke="currentColor"
			stroke-width="2"
		>
			<path d="M21 12.79A9 9 0 1 1 11.21 3 7 7 0 0 0 21 12.79z" />
		</svg>
	</button>
	{#if open}
		<div
			role="menu"
			class="absolute right-0 top-full mt-2 z-30 w-40 ui-card shadow-lg p-1"
		>
			{#each options as option (option.mode)}
				<button
					type="button"
					role="menuitemradio"
					aria-checked={modeState.current === option.mode}
					class="w-full flex items-center justify-between px-2 py-1.5 rounded-sm text-sm hover:bg-hover {modeState.current ===
					option.mode
						? 'text-ink'
						: 'text-muted'}"
					onclick={() => {
						setThemeMode(option.mode);
						open = false;
					}}
				>
					<span>{t(option.label)}</span>
					{#if modeState.current === option.mode}
						<span aria-hidden="true">✓</span>
					{/if}
				</button>
			{/each}
		</div>
	{/if}
</div>
