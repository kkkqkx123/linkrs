<script lang="ts">
	import { onDestroy, onMount } from 'svelte';
	import { page } from '$app/state';
	import { getLocale, t } from '$i18n';
	import { canManageUsers } from '$stores/connection';
	import { sidebarCollapsed, toggleSidebar } from '$stores/ui';
	import { storage } from '$utils/storage';
	import { fromStore } from 'svelte/store';
	import {
		GROUP_ORDER,
		MENU_ITEMS,
		groupLabels,
		type MenuItem,
	} from '$config/navigation';

	const path = $derived(page.url.pathname);
	const managesUsers = fromStore(canManageUsers);

	// ---- Sidebar width: drag to resize, persisted in localStorage ----
	// The lower bound is the physically honest value: icon plus gap plus link
	// padding. At that width the icon stays whole and the label collapses to
	// zero instead of leaving dead space. The upper bound keeps long labels on
	// one line; the default is only a fallback, the first load fits the measured
	// content width.
	const SIDEBAR_DEFAULT = 176;
	const SIDEBAR_MIN = 76;
	const SIDEBAR_MAX = 300;
	// Icon-only rail used when the window is too narrow for labels. Narrower
	// than the drag lower bound because the label column is gone entirely.
	const SIDEBAR_RAIL = 64;
	const SNAP_PX = 6;
	const WIDTH_KEY = 'layout.sidebar-width';

	interface StoredWidth {
		width: number;
		/** Language the width was measured in; labels of another language differ. */
		locale: string;
	}

	const collapsedStore = fromStore(sidebarCollapsed);
	const collapsed = $derived(collapsedStore.current);

	function clampWidth(value: number): number {
		return Math.min(SIDEBAR_MAX, Math.max(SIDEBAR_MIN, value));
	}

	/** Stored width; a bare number is the pre-locale entry and still counts. */
	function readStoredWidth(): StoredWidth | null {
		const saved = storage.get<unknown>(WIDTH_KEY);
		if (typeof saved === 'number' && Number.isFinite(saved)) {
			return { width: clampWidth(saved), locale: '' };
		}
		if (saved && typeof saved === 'object') {
			const record = saved as Partial<StoredWidth>;
			if (typeof record.width === 'number' && Number.isFinite(record.width)) {
				return {
					width: clampWidth(record.width),
					locale: typeof record.locale === 'string' ? record.locale : '',
				};
			}
		}
		return null;
	}

	const storedWidth = readStoredWidth();
	let width = $state(storedWidth?.width ?? SIDEBAR_DEFAULT);
	let resizing = $state(false);
	let navEl: HTMLElement | null = null;

	/** Rendered width: the icon rail while collapsed, the draggable width above. */
	const railWidth = $derived(collapsed ? SIDEBAR_RAIL : width);

	function persist() {
		const entry: StoredWidth = {
			width: Math.round(width),
			locale: getLocale(),
		};
		storage.set(WIDTH_KEY, entry);
	}

	/**
	 * Width that fits the widest label exactly. The link itself is clipped by
	 * `overflow: hidden`, so its scrollWidth never reports the untruncated text;
	 * the label span is the element whose scrollWidth does. Take the widest
	 * label across all rows, then add the fixed parts of a row — icon column,
	 * gap, link padding and the transparent accent border.
	 */
	function measureFitWidth(): number {
		const rows = navEl?.querySelectorAll('a') ?? [];
		const firstRow = rows[0];
		if (!firstRow) return SIDEBAR_DEFAULT;

		let widestLabel = 0;
		rows.forEach((row) => {
			const text = row.querySelector<HTMLElement>('span.truncate');
			if (text) widestLabel = Math.max(widestLabel, text.scrollWidth);
		});
		if (widestLabel === 0) return SIDEBAR_DEFAULT;

		const style = getComputedStyle(firstRow);
		const icon = firstRow.querySelector<HTMLElement>('span');
		const iconWidth = icon?.getBoundingClientRect().width ?? 20;
		const gap = parseFloat(style.gap || style.columnGap) || 8;
		const padding =
			parseFloat(style.paddingLeft) +
			parseFloat(style.paddingRight) +
			parseFloat(style.borderLeftWidth) +
			parseFloat(style.borderRightWidth);

		return Math.min(
			SIDEBAR_MAX,
			Math.max(
				SIDEBAR_MIN,
				Math.ceil(widestLabel + iconWidth + gap + padding) + 1,
			),
		);
	}

	function fitWidth() {
		width = measureFitWidth();
		persist();
	}

	onMount(() => {
		// The stored width already fits the language it was measured in, so it
		// renders without a jump. Only a missing entry or a language change
		// needs a measurement, and that has to wait for the fonts: a width taken
		// from the fallback face would clip the labels.
		const locale = getLocale();
		if (storedWidth && storedWidth.locale === locale) return;
		document.fonts.ready.then(() => {
			width = measureFitWidth();
			persist();
		});
	});

	let endResize: (() => void) | null = null;

	function startResize(e: PointerEvent) {
		e.preventDefault();
		resizing = true;
		document.body.style.cursor = 'col-resize';
		document.body.style.userSelect = 'none';
		const startX = e.clientX;
		const startWidth = width;
		const fit = measureFitWidth();

		function onMove(ev: PointerEvent) {
			let next = startWidth + (ev.clientX - startX);
			if (Math.abs(next - fit) <= SNAP_PX) next = fit;
			width = Math.min(SIDEBAR_MAX, Math.max(SIDEBAR_MIN, next));
		}
		function onUp() {
			resizing = false;
			document.body.style.cursor = '';
			document.body.style.userSelect = '';
			persist();
			endResize = null;
			window.removeEventListener('pointermove', onMove);
			window.removeEventListener('pointerup', onUp);
			window.removeEventListener('pointercancel', onUp);
		}
		endResize = onUp;
		window.addEventListener('pointermove', onMove);
		window.addEventListener('pointerup', onUp);
		window.addEventListener('pointercancel', onUp);
	}

	// A drag interrupted by unmount (or pointercancel above) must not leave
	// the whole page unselectable.
	onDestroy(() => endResize?.());

	const visibleItems = $derived(
		MENU_ITEMS.filter((item) => !item.requiresUsers || managesUsers.current),
	);

	const groupedItems = $derived(
		GROUP_ORDER.map((group) => ({
			group,
			label: groupLabels[group],
			items: visibleItems.filter((item) => item.group === group),
		})).filter((section) => section.items.length > 0),
	);

	function isActive(item: MenuItem): boolean {
		if (!item.route) return false;
		if (item.route === '/') return path === '/';
		return path.startsWith(item.route);
	}

	// The graph canvas (cytoscape) is lazily imported on first use; hovering a
	// graph-using entry prefetches that chunk so the first render does not wait
	// on an 800 KiB download.
	const GRAPH_ROUTES = ['/schema', '/console'];
	let prefetchedGraph = false;
	function prefetchGraphChunk(item: MenuItem): void {
		if (prefetchedGraph) return;
		const route = item.route ?? item.key;
		if (!GRAPH_ROUTES.some((prefix) => route.startsWith(prefix))) return;
		prefetchedGraph = true;
		void import('cytoscape');
	}
</script>

<div
	class="flex flex-shrink-0 relative"
	style="width: {railWidth}px; min-width: {collapsed
		? SIDEBAR_RAIL
		: SIDEBAR_MIN}px"
>
	<aside
		class="w-full bg-nav text-nav-text flex flex-col overflow-y-auto overflow-x-hidden transition-colors duration-300 {resizing
			? 'pointer-events-none select-none'
			: ''}"
	>
		<div class="py-5 border-b border-nav-border {collapsed ? 'px-2' : 'px-5'}">
			<a
				href="/"
				class="block text-base font-bold text-nav-brand truncate whitespace-nowrap overflow-hidden {collapsed
					? 'text-center'
					: ''}"
				title="Linkrs"
			>
				{collapsed ? 'L' : 'Linkrs'}
			</a>
			{#if !collapsed}
				<p class="text-xs mt-2 text-nav-muted">
					{t('app.title')}
				</p>
			{/if}
		</div>
		<nav bind:this={navEl} class="flex-1 py-2">
			<ul class="ui-nav">
				{#each groupedItems as section (section.group)}
					{#if !collapsed}
						<li class="ui-nav-title" aria-hidden="true">{t(section.label)}</li>
					{/if}
					{#each section.items as item (item.key)}
						<li>
							<a
								href={item.route}
								title={t(item.label)}
								onpointerenter={() => prefetchGraphChunk(item)}
								class="flex items-center gap-2 overflow-hidden whitespace-nowrap {collapsed
									? 'justify-center px-2'
									: ''} {isActive(item) ? 'active' : ''}"
							>
								<!-- Fixed-width icon column so every row starts its label at the same x -->
								<span
									class="flex-shrink-0 w-5 text-center flex items-center justify-center"
								>
									<item.icon size={18} />
								</span>
								<span
									class="min-w-0 flex-1 truncate {collapsed ? 'hidden' : ''}"
									>{t(item.label)}</span
								>
							</a>
						</li>
					{/each}
				{/each}
			</ul>
		</nav>
		<div
			class="flex-shrink-0 border-t border-nav-border py-2 {collapsed
				? 'px-2'
				: 'px-4'} flex {collapsed ? 'justify-center' : 'justify-end'}"
		>
			<button
				type="button"
				class="text-nav-muted hover:text-nav-brand p-1 rounded-sm transition-colors"
				title={t('sidebar.toggle')}
				aria-label={t('sidebar.toggle')}
				aria-pressed={collapsed}
				onclick={toggleSidebar}
			>
				<svg
					class="w-4 h-4"
					xmlns="http://www.w3.org/2000/svg"
					viewBox="0 0 24 24"
					fill="none"
					stroke="currentColor"
					stroke-width="2"
					stroke-linecap="round"
					stroke-linejoin="round"
				>
					{#if collapsed}
						<path d="m6 17 5-5-5-5" />
						<path d="m13 17 5-5-5-5" />
					{:else}
						<path d="m11 17-5-5 5-5" />
						<path d="m18 17-5-5 5-5" />
					{/if}
				</svg>
			</button>
		</div>
	</aside>
	{#if !collapsed}
		<div
			role="separator"
			aria-orientation="vertical"
			aria-valuenow={Math.round(width)}
			aria-valuemin={SIDEBAR_MIN}
			aria-valuemax={SIDEBAR_MAX}
			title="{t('sidebar.resizeHint')} ({t('sidebar.fitHint')})"
			class="absolute top-0 right-[-6px] w-3 h-full cursor-col-resize touch-none z-10 flex justify-center {resizing
				? 'bg-primary/40'
				: 'bg-transparent hover:bg-primary/25'} transition-colors"
			onpointerdown={startResize}
			ondblclick={fitWidth}
		>
			<div class="w-1 h-full bg-current opacity-0"></div>
		</div>
	{/if}
</div>
