<script lang="ts">
	import { t } from '$i18n';
	import { connectionStore } from '$stores/connection';
	import type { UiRole } from '$lib/auth/roles';
	import { goto } from '$app/navigation';
	import SpaceSelector from '$components/business/SpaceSelector.svelte';
	import LanguageSwitcher from '$components/common/LanguageSwitcher.svelte';
	import ThemeToggle from '$components/common/ThemeToggle.svelte';
	import HealthMonitor from '$components/business/monitoring/HealthMonitor.svelte';
	import { toggleDensity, density, openCommandPalette } from '$stores/ui';
	import { fromStore } from 'svelte/store';
	import { modifierLabel } from '$utils/platform';
	import { Rows3, Search, User, MoreHorizontal } from '@lucide/svelte';

	const densityState = fromStore(density);
	function densityLabel(d: 'comfortable' | 'dense'): string {
		return d === 'dense' ? t('ui.density.dense') : t('ui.density.comfortable');
	}

	const store = fromStore(connectionStore);

	// Below the desktop breakpoint the secondary appearance controls move into
	// a menu so the single header row keeps fitting the viewport.
	let appearanceMenuOpen = $state(false);
	let appearanceEl: HTMLDivElement | null = null;

	function closeAppearanceMenu(event: PointerEvent) {
		if (!appearanceEl?.contains(event.target as Node)) {
			appearanceMenuOpen = false;
		}
	}

	function roleLabel(role: UiRole | null): string {
		if (role === 'admin') return t('auth.role.admin');
		if (role === 'operator') return t('auth.role.operator');
		if (role === 'viewer') return t('auth.role.viewer');
		return '';
	}
</script>

<svelte:window
	onpointerdown={(event) => {
		if (appearanceMenuOpen) closeAppearanceMenu(event);
	}}
	onkeydown={(event) => {
		if (appearanceMenuOpen && event.key === 'Escape')
			appearanceMenuOpen = false;
	}}
/>

<header
	class="bg-surface border-b border-line flex items-center justify-between gap-3 px-4 md:px-7 flex-shrink-0 transition-colors duration-300"
	style="height: var(--comp-height-top)"
>
	<div class="flex items-center gap-3 min-w-0">
		<span class="text-base font-semibold text-ink whitespace-nowrap"
			>{t('app.title')}</span
		>
		{#if store.current.isVerified}
			<div class="h-4 w-px bg-line"></div>
			<SpaceSelector />
		{/if}
	</div>
	<div class="flex items-center gap-3 flex-shrink-0">
		<button
			type="button"
			class="ui-btn ui-btn-ghost ui-btn-sm"
			onclick={openCommandPalette}
			title={t('palette.open')}
			aria-label={t('palette.open')}
		>
			<Search size={16} />
			<kbd class="ui-kbd hidden md:inline-flex">{modifierLabel()} K</kbd>
		</button>
		<HealthMonitor />
		<div class="hidden lg:flex items-center gap-3">
			<LanguageSwitcher />
			<ThemeToggle />
			<button
				type="button"
				class="ui-icon-btn"
				title={densityLabel(densityState.current)}
				aria-label={densityLabel(densityState.current)}
				onclick={toggleDensity}
			>
				<Rows3 size={16} />
			</button>
		</div>
		<div class="relative lg:hidden" bind:this={appearanceEl}>
			<button
				type="button"
				class="ui-icon-btn"
				aria-label={t('common.more')}
				aria-expanded={appearanceMenuOpen}
				onclick={() => (appearanceMenuOpen = !appearanceMenuOpen)}
			>
				<MoreHorizontal size={16} />
			</button>
			{#if appearanceMenuOpen}
				<div
					class="absolute right-0 top-full mt-2 z-20 w-56 ui-card shadow-lg p-3 flex flex-col items-start gap-3"
				>
					<LanguageSwitcher />
					<ThemeToggle />
					<button
						type="button"
						class="ui-btn ui-btn-soft ui-btn-sm w-full justify-start"
						onclick={toggleDensity}
					>
						<Rows3 size={16} />
						{densityLabel(densityState.current)}
					</button>
				</div>
			{/if}
		</div>
		{#if store.current.isVerified}
			{#if store.current.mustChangePassword}
				<span class="ui-badge ui-badge-warn">
					{t('login.mustChangePassword')}
				</span>
			{/if}
			<span
				class="hidden lg:flex items-center gap-2 text-sm text-muted whitespace-nowrap"
			>
				<User size={16} />
				{store.current.connectionInfo.username}
			</span>
			{#if store.current.role}
				<span class="ui-badge ui-badge-info hidden lg:inline-flex">
					{roleLabel(store.current.role)}
				</span>
			{/if}
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={async () => {
					await connectionStore.logout();
					goto('/login');
				}}
				disabled={store.current.isLoading}
			>
				{t('common.logout')}
			</button>
		{/if}
	</div>
</header>
