<script lang="ts">
	import { onMount } from 'svelte';
	import { goto } from '$app/navigation';
	import { fromStore, get } from 'svelte/store';
	import { page } from '$app/state';
	import { t } from '$i18n';
	import { isAuthenticated, connectionStore } from '$stores/connection';
	import {
		applyRouteDensity,
		openCommandPalette,
		toggleShortcutHelp,
	} from '$stores/ui';
	import { pageLayout } from '$lib/config/navigation';
	import LoadingScreen from '$components/common/LoadingScreen.svelte';
	import CommandPalette from '$components/common/CommandPalette.svelte';
	import Header from '$components/layout/Header.svelte';
	import Sidebar from '$components/layout/Sidebar.svelte';
	import ForcePasswordChange from '$components/layout/ForcePasswordChange.svelte';
	import ShortcutHelpDialog from '$components/common/ShortcutHelpDialog.svelte';

	let { children } = $props();

	let checking = $state(true);
	const authState = fromStore(isAuthenticated);
	const connectionState = fromStore(connectionStore);

	// Page layout mode comes from the navigation config (single source): canvas
	// pages (graph, data browser, schema) fill the working area with a definite
	// height for flex-1 chains; doc pages stay centered with a readable width.
	const canvas = $derived(pageLayout(page.url.pathname) === 'canvas');

	$effect(() => {
		applyRouteDensity(page.url.pathname);
	});

	onMount(() => {
		window.addEventListener('keydown', handleGlobalKeydown);
		return () => window.removeEventListener('keydown', handleGlobalKeydown);
	});

	onMount(async () => {
		if (!get(isAuthenticated)) {
			const state = get(connectionStore);
			if (state.isConnected && !state.isVerified) {
				await connectionStore.checkHealth();
			}
			if (!get(isAuthenticated)) {
				await goto('/login');
				return;
			}
		}
		checking = false;
	});

	/** Ctrl/Cmd+K opens the command palette; `?` outside inputs opens help. */
	function handleGlobalKeydown(e: KeyboardEvent) {
		if ((e.ctrlKey || e.metaKey) && (e.key === 'k' || e.key === 'K')) {
			e.preventDefault();
			openCommandPalette();
			return;
		}
		if (e.key === 'F1') {
			e.preventDefault();
			toggleShortcutHelp();
			return;
		}
		if (e.key !== '?' || e.ctrlKey || e.metaKey || e.altKey) return;
		const target = e.target as HTMLElement | null;
		if (
			target &&
			(target.tagName === 'INPUT' ||
				target.tagName === 'TEXTAREA' ||
				target.tagName === 'SELECT' ||
				target.isContentEditable)
		) {
			return;
		}
		e.preventDefault();
		toggleShortcutHelp();
	}
</script>

{#if checking}
	<LoadingScreen />
{:else if authState.current && connectionState.current.mustChangePassword}
	<ForcePasswordChange />
{:else if authState.current}
	<div
		class="flex h-dvh overflow-hidden bg-page transition-colors duration-300"
	>
		<Sidebar />
		<div class="flex flex-col flex-1 min-w-0">
			<Header />
			<main
				class="flex-1 overflow-auto py-4 px-4 md:py-8 md:px-7 bg-page transition-colors duration-300"
			>
				<div
					class={canvas
						? 'flex h-full w-full flex-col'
						: 'max-w-(--page-max) mx-auto w-full'}
				>
					{@render children()}
				</div>
			</main>
		</div>
	</div>
	<CommandPalette />
	<ShortcutHelpDialog />
{:else}
	<p class="p-6 text-sm text-muted">
		{t('common.redirecting')}
	</p>
{/if}
