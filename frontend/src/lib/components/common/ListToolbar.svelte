<script lang="ts">
	import type { Snippet } from 'svelte';

	/**
	 * Search / filter / action row above a list. The search box renders only
	 * when a placeholder is supplied, so tables without a text filter keep a
	 * plain toolbar for their select and action controls.
	 */
	let {
		search = $bindable(''),
		placeholder,
		onSearchChange,
		children,
		actions,
	}: {
		search?: string;
		placeholder?: string;
		onSearchChange?: (value: string) => void;
		children?: Snippet;
		actions?: Snippet;
	} = $props();
</script>

<div class="ui-toolbar">
	{#if placeholder}
		<input
			type="search"
			class="ui-input ui-input-sm w-64"
			{placeholder}
			value={search}
			oninput={(event) => {
				search = event.currentTarget.value;
				onSearchChange?.(search);
			}}
		/>
	{/if}
	{#if children}
		{@render children()}
	{/if}
	{#if actions}
		<div class="ml-auto flex flex-wrap items-center gap-2">
			{@render actions()}
		</div>
	{/if}
</div>
