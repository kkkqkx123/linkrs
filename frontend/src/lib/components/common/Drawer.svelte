<script lang="ts">
	import type { Snippet } from 'svelte';
	import { t } from '$i18n';
	import IconButton from '$components/common/IconButton.svelte';

	/**
	 * Right-side drawer shell: dimmed mask plus a side panel with a title
	 * header and a close button. Use this instead of hand-rolling the overlay
	 * so mask semantics, escape handling, focus and chrome stay identical
	 * everywhere.
	 */
	let {
		open = true,
		title,
		onClose,
		class: klass = '',
		children,
		footer,
	}: {
		open?: boolean;
		title: string;
		onClose: () => void;
		/** Extra classes for the drawer panel, e.g. a custom width. */
		class?: string;
		children: Snippet;
		footer?: Snippet;
	} = $props();

	const titleId = `drawer-title-${Math.random().toString(36).slice(2, 9)}`;
	let panelEl = $state<HTMLElement | null>(null);

	// Same ownership as the modal: focus moves into the panel and the page
	// behind stops scrolling while the drawer is open.
	$effect(() => {
		if (!open) return;
		const previous = document.body.style.overflow;
		document.body.style.overflow = 'hidden';
		requestAnimationFrame(() => panelEl?.focus());
		return () => {
			document.body.style.overflow = previous;
		};
	});
</script>

<svelte:window
	onkeydown={(event) => {
		if (open && event.key === 'Escape') onClose();
	}}
/>

{#if open}
	<div class="fixed inset-0 z-40 flex justify-end">
		<div
			role="presentation"
			class="absolute inset-0 bg-mask"
			onclick={onClose}
		></div>
		<div
			bind:this={panelEl}
			class="ui-drawer outline-none {klass}"
			role="dialog"
			aria-modal="true"
			aria-labelledby={titleId}
			tabindex="-1"
		>
			<div class="ui-card-head">
				<h2 id={titleId}>{title}</h2>
				<IconButton onclick={onClose} label={t('common.close')} size={18} />
			</div>
			<div class="p-6 overflow-y-auto flex-1">
				{@render children()}
			</div>
			{#if footer}
				<div class="px-6 py-4 border-t border-line flex justify-end gap-2">
					{@render footer()}
				</div>
			{/if}
		</div>
	</div>
{/if}
