<script lang="ts">
	import type { Snippet } from 'svelte';
	import type { LucideIcon } from '@lucide/svelte';
	import EmptyState from '$components/common/EmptyState.svelte';
	import LoadingState from '$components/common/LoadingState.svelte';

	/**
	 * Shared loading / error / empty branch for list views. Pages render one
	 * state component instead of repeating the same three-way conditional
	 * around every table.
	 */
	let {
		loading = false,
		error = null,
		empty = false,
		emptyMessage = '',
		emptyHint,
		icon,
		children,
	}: {
		loading?: boolean;
		error?: string | null;
		empty?: boolean;
		emptyMessage?: string;
		emptyHint?: string;
		icon?: LucideIcon;
		children?: Snippet;
	} = $props();
</script>

{#if loading}
	<LoadingState />
{:else if error}
	<p class="ui-alert ui-alert-error">{error}</p>
{:else if empty}
	<EmptyState {icon} message={emptyMessage} hint={emptyHint} />
{:else}
	{@render children?.()}
{/if}
