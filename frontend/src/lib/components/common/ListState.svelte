<script lang="ts">
	import type { Snippet } from 'svelte';
	import type { LucideIcon } from '@lucide/svelte';
	import EmptyState from '$components/common/EmptyState.svelte';
	import LoadingState from '$components/common/LoadingState.svelte';

	/**
	 * Shared loading / error / empty branch for list views. Pages render one
	 * state component instead of repeating the same three-way conditional
	 * around every table.
	 *
	 * A failed request keeps whatever rows are already rendered below the
	 * alert, and a refresh over existing rows dims them instead of replacing
	 * them, so the list never flashes "empty" while a request is in flight.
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

{#if error}
	<p class="ui-alert ui-alert-error">{error}</p>
{/if}
{#if loading && empty}
	<LoadingState />
{:else if empty && !error}
	<EmptyState {icon} message={emptyMessage} hint={emptyHint} />
{:else if !empty}
	<div class="ui-list-body" aria-busy={loading} data-loading={loading}>
		{@render children?.()}
	</div>
{/if}
