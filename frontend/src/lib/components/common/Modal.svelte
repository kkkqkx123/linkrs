<script lang="ts">
	import type { Snippet } from 'svelte';
	import { t } from '$i18n';
	import IconButton from '$components/common/IconButton.svelte';

	/**
	 * Centered dialog shell: dimmed mask, card panel, title header with a close
	 * button, optional footer row. Every modal in the app should render through
	 * this component so mask semantics, escape handling, focus and chrome stay
	 * identical.
	 */
	let {
		open = true,
		title,
		onClose,
		size = 'md',
		class: klass = '',
		children,
		footer,
	}: {
		open?: boolean;
		title: string;
		onClose: () => void;
		/** Panel width tier; every tier is clamped to the viewport. */
		size?: 'sm' | 'md' | 'lg';
		/** Extra classes for the card panel. */
		class?: string;
		children: Snippet;
		footer?: Snippet;
	} = $props();

	/* Width tiers, each clamped so a dialog can never bleed off a narrow
	   window. Callers pick a tier instead of hand-rolling a width. */
	const SIZES = {
		sm: 'w-[min(22rem,calc(100vw-2rem))]',
		md: 'w-[min(24rem,calc(100vw-2rem))]',
		lg: 'w-[min(28rem,calc(100vw-2rem))]',
	} as const;

	const titleId = `modal-title-${Math.random().toString(36).slice(2, 9)}`;
	let panelEl = $state<HTMLElement | null>(null);

	// The dialog owns focus and background scrolling while it is open: focus
	// moves into the panel and the page behind stops scrolling. Both are
	// restored when the dialog closes or unmounts.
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
	<div
		class="fixed inset-0 z-40 flex items-center justify-center p-4"
		role="dialog"
		aria-modal="true"
		aria-labelledby={titleId}
	>
		<div
			role="presentation"
			class="absolute inset-0 bg-mask"
			onclick={onClose}
		></div>
		<div
			bind:this={panelEl}
			tabindex="-1"
			class="relative ui-card ui-card-flush shadow-lg {SIZES[
				size
			]} max-h-[85vh] flex flex-col outline-none {klass}"
		>
			<div class="ui-card-head">
				<h2 id={titleId}>{title}</h2>
				<IconButton onclick={onClose} label={t('common.close')} size={18} />
			</div>
			<div class="p-4 md:p-6 overflow-y-auto">
				{@render children()}
			</div>
			{#if footer}
				<div
					class="px-4 md:px-6 py-4 border-t border-line flex justify-end gap-2"
				>
					{@render footer()}
				</div>
			{/if}
		</div>
	</div>
{/if}
