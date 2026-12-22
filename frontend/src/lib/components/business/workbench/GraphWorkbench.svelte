<script lang="ts">
	import { SvelteSet } from 'svelte/reactivity';
	import { get, fromStore } from 'svelte/store';

	import { t } from '$i18n';
	import { Link2, Undo2, AlertTriangle } from '@lucide/svelte';
	import IconButton from '$components/common/IconButton.svelte';
	import { graphStore, type EdgeDetail, type NodeDetail } from '$stores/graph';
	import { schemaStore } from '$stores/schema';
	import { notificationStore } from '$stores/notification';
	import { graphService } from '$services/graph';
	import { theme } from '$stores/theme';
	import { getLayoutOptions } from '$utils/graphLayout';
	import { LABEL_HIDE_ZOOM } from '$utils/graphLimits';
	import { storage } from '$utils/storage';
	import { makeEdgeId } from '$utils/cytoscapeConfig';
	import CytoscapeCanvas from '$components/common/CytoscapeCanvas.svelte';
	import type { GraphData, GraphStyleConfig, LayoutType } from '$types/graph';
	import type cytoscape from 'cytoscape';

	let { seedExplorer = false, framed = true }: { seedExplorer?: boolean; framed?: boolean } = $props();

	let seedVid = $state('');
	let nodeListOpen = $state(false);
	let nodeLabelFields = $state<Record<string, string[]>>({});
	let edgeLabelFields = $state<Record<string, string[]>>({});
	let stylePanelOpen = $state(false);
	let filterPanelOpen = $state(false);
	let exportOpen = $state(false);
	let sceneOpen = $state(false);
	let sceneName = $state('');
	let scenes = $state<
		Array<{ name: string; savedAt: number; data: GraphData }>
	>(
		storage.get<Array<{ name: string; savedAt: number; data: GraphData }>>(
			'graph.scenes',
			[],
		) ?? [],
	);
	let exportMenuEl = $state<HTMLDivElement | null>(null);

	/** Close the export dropdown when focus leaves its container. */
	function handleExportFocusOut(e: FocusEvent) {
		if (exportMenuEl && !exportMenuEl.contains(e.relatedTarget as Node)) {
			exportOpen = false;
		}
	}

	/** Keyboard support for the export menu: arrows cycle between the
	 * items, Escape closes and restores focus to the trigger button. */
	function handleMenuKeydown(e: KeyboardEvent) {
		const target = e.target as HTMLElement;
		if (e.key === 'Escape') {
			e.preventDefault();
			exportOpen = false;
			const trigger = exportMenuEl?.querySelector<HTMLButtonElement>(
				'button[aria-haspopup="menu"]',
			);
			trigger?.focus();
			return;
		}
		const items = [
			...(exportMenuEl?.querySelectorAll<HTMLButtonElement>(
				'[role="menuitem"]',
			) ?? []),
		];
		if (items.length === 0) return;
		if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
		e.preventDefault();
		const current = items.indexOf(
			items.find((item) => item === target) ?? items[0],
		);
		const next =
			e.key === 'ArrowDown'
				? (current + 1) % items.length
				: (current - 1 + items.length) % items.length;
		items[next].focus();
	}

	// Move focus into the menu as soon as it opens so arrow keys work.
	$effect(() => {
		if (!exportOpen) return;
		requestAnimationFrame(() => {
			exportMenuEl
				?.querySelector<HTMLButtonElement>('[role="menuitem"]')
				?.focus();
		});
	});
	let cyInstance = $state<cytoscape.Core | null>(null);
	let relayoutToken = $state(0);
	let isExpanding = $state(false);
	let initError = $state<string | null>(null);
	let layoutDuration = $state(0);
	let syncDuration = $state(0);
	const expandedNodes = new SvelteSet<string>();
	const failedNodes = new SvelteSet<string>();
	// Explore stack: one entry per successful expansion, holding the element ids
	// that step added, so undo can remove exactly that step's contribution.
	const exploreStack = $state<
		{ nodeId: string; nodeIds: string[]; edgeIds: string[] }[]
	>([]);

	const graphState = fromStore(graphStore);
	const themeState = fromStore(theme);

	let layout = $derived(graphState.current.layout);
	let graphData = $derived(graphState.current.graphData);
	let detailPanelVisible = $derived(graphState.current.detailPanelVisible);
	let detailData = $derived(graphState.current.detailData);
	let detailType = $derived(graphState.current.detailType);
	let nodeStyles = $derived(graphState.current.nodeStyles);
	let edgeStyles = $derived(graphState.current.edgeStyles);
	let storeZoom = $derived(graphState.current.zoom);
	let isDark = $derived(themeState.current === 'dark');
	let searchQuery = $derived(graphState.current.searchQuery);
	let filterTags = $derived(graphState.current.filterTags);
	let filterEdgeTypes = $derived(graphState.current.filterEdgeTypes);
	let simplifiedMode = $derived(graphState.current.simplifiedMode);
	let layoutParams = $derived(graphState.current.layoutParams);
	let nodeTotal = $derived(graphState.current.nodeTotal);
	let edgeTotal = $derived(graphState.current.edgeTotal);
	let truncated = $derived(graphState.current.truncated);
	let hideLabels = $derived(storeZoom < LABEL_HIDE_ZOOM);

	const layoutOptions = getLayoutOptions();

	function buildStyleConfig(): GraphStyleConfig {
		return {
			nodes: Object.fromEntries(
				Object.entries(nodeStyles).map(([k, v]) => [
					k,
					{ color: v.color, size: v.size, labelProperty: v.labelProperty },
				]),
			),
			edges: Object.fromEntries(
				Object.entries(edgeStyles).map(([k, v]) => [
					k,
					{ color: v.color, width: v.width, labelProperty: v.labelProperty },
				]),
			),
		};
	}

	const styleConfig = $derived(buildStyleConfig());

	$effect(() => {
		if (graphData) {
			const nFields: Record<string, Set<string>> = {};
			const eFields: Record<string, Set<string>> = {};
			for (const n of graphData.nodes) {
				nFields[n.tag] ??= new Set();
				for (const k of Object.keys(n.properties)) nFields[n.tag].add(k);
			}
			for (const e of graphData.edges) {
				eFields[e.type] ??= new Set();
				for (const k of Object.keys(e.properties)) eFields[e.type].add(k);
			}
			nodeLabelFields = Object.fromEntries(
				Object.entries(nFields).map(([k, v]) => [k, [...v]]),
			);
			edgeLabelFields = Object.fromEntries(
				Object.entries(eFields).map(([k, v]) => [k, [...v]]),
			);
		} else {
			nodeLabelFields = {};
			edgeLabelFields = {};
		}
	});

	$effect(() => {
		const cy = cyInstance;
		if (!cy || !graphData) return;
		const query = searchQuery.toLowerCase();
		const hasFilter = filterTags.size > 0 || filterEdgeTypes.size > 0;
		const hasSearch = query.length > 0;

		cy.batch(() => {
			cy.elements().removeClass(
				'search-match search-dimmed filter-hidden simplified-hidden',
			);

			if (!hasSearch && !hasFilter && !simplifiedMode) return;

			if (hasSearch) {
				cy.nodes().forEach((node) => {
					const data = node.data() as Record<string, unknown>;
					const id = String(data.id ?? '').toLowerCase();
					const label = String(data.label ?? '').toLowerCase();
					const props = data.props as Record<string, unknown> | undefined;
					const propMatch = props
						? Object.values(props).some((v) =>
								String(v).toLowerCase().includes(query),
							)
						: false;
					if (id.includes(query) || label.includes(query) || propMatch) {
						node.addClass('search-match');
					} else {
						node.addClass('search-dimmed');
					}
				});
			}

			if (hasFilter) {
				cy.nodes().forEach((node) => {
					const tag = node.data('_tag') as string;
					if (filterTags.size > 0 && !filterTags.has(tag)) {
						node.addClass('filter-hidden');
					}
				});
				cy.edges().forEach((edge) => {
					const type = edge.data('_type') as string;
					if (filterEdgeTypes.size > 0 && !filterEdgeTypes.has(type)) {
						edge.addClass('filter-hidden');
					}
				});
			}

			if (simplifiedMode) {
				cy.nodes().forEach((node) => {
					const degree = node.degree(false);
					if (degree <= 1) {
						node.addClass('simplified-hidden');
					}
				});
			}
		});
	});

	/** Search hits for the match list. The predicate mirrors the canvas
	 * highlight effect: id plus any property value contains the query. */
	function matchesSearch(
		node: { id: string; properties: Record<string, unknown> },
		query: string,
	): boolean {
		const q = query.toLowerCase();
		if (node.id.toLowerCase().includes(q)) return true;
		return Object.values(node.properties).some((v) =>
			String(v).toLowerCase().includes(q),
		);
	}

	const SEARCH_MATCH_LIMIT = 50;
	/** Total hits plus the first page of them for the floating list. */
	const searchMatches = $derived.by(() => {
		if (!graphData || !searchQuery.trim()) {
			return { total: 0, items: [] as { id: string; tag: string }[] };
		}
		const items: { id: string; tag: string }[] = [];
		let total = 0;
		for (const node of graphData.nodes) {
			if (!matchesSearch(node, searchQuery)) continue;
			total += 1;
			if (items.length < SEARCH_MATCH_LIMIT) {
				items.push({ id: node.id, tag: node.tag });
			}
		}
		return { total, items };
	});

	/** Focus a listed hit: select it on the canvas, zoom in and center. */
	function jumpToMatch(id: string) {
		if (!cyInstance) return;
		const ele = cyInstance.getElementById(id);
		if (ele.empty()) return;
		cyInstance.elements().unselect();
		ele.select();
		cyInstance.zoom(Math.max(cyInstance.zoom(), 1.5));
		cyInstance.center(ele);
	}

	function handleNodeTap(data: {
		id: string;
		_tag?: string;
		label?: string;
		props?: Record<string, unknown>;
	}) {
		graphStore.selectNode(data.id);
		const detail: NodeDetail = {
			id: data.id,
			tag: data._tag || 'unknown',
			properties: data.props ?? {},
		};
		graphStore.showDetail(detail, 'node');
		void expandNode(data.id);
	}

	function handleEdgeTap(data: {
		id: string;
		source: string;
		target: string;
		_type?: string;
		_rank?: number;
		props?: Record<string, unknown>;
	}) {
		graphStore.selectEdge(data.id);
		const detail: EdgeDetail = {
			id: data.id,
			type: data._type || 'unknown',
			source: data.source,
			target: data.target,
			rank: data._rank || 0,
			properties: data.props ?? {},
		};
		graphStore.showDetail(detail, 'edge');
	}

	function handleBackgroundTap() {
		if (cyInstance) cyInstance.elements().unselect();
		graphStore.clearSelection();
	}

	async function expandNode(id: string) {
		if (expandedNodes.has(id)) return;
		const space = get(schemaStore).currentSpace;
		if (!space) {
			notificationStore.warning('notification.selectSpaceFirst');
			return;
		}
		expandedNodes.add(id);
		failedNodes.delete(id);
		isExpanding = true;
		try {
			const neighbors = await graphService.vertices.getNeighbors(id, space);
			const nodes = neighbors.map((n) => ({
				id: n.vid,
				tag: n.tag,
				properties: n.properties,
			}));
			const edges = neighbors.map((n) => {
				const source = n.direction === 'OUT' ? id : n.vid;
				const target = n.direction === 'OUT' ? n.vid : id;
				return {
					id: makeEdgeId(source, target, n.edge_type, n.rank),
					type: n.edge_type,
					source,
					target,
					rank: n.rank,
					properties: {},
				};
			});
			graphStore.mergeGraphData({ nodes, edges });
			exploreStack.push({
				nodeId: id,
				nodeIds: nodes.map((n) => n.id),
				edgeIds: edges.map((e) => e.id),
			});
			relayoutToken += 1;
		} catch (err) {
			expandedNodes.delete(id);
			failedNodes.add(id);
			notificationStore.error(
				'notification.loadNeighborsFailed',
				undefined,
				err instanceof Error ? err.message : undefined,
			);
		} finally {
			isExpanding = false;
		}
	}

	function retryExpand(id: string) {
		expandedNodes.delete(id);
		void expandNode(id);
	}

	function handleLayoutChange(e: Event) {
		const val = (e.target as HTMLSelectElement).value as LayoutType;
		graphStore.setLayout(val);
	}

	/** Remove the most recent expansion step's elements from the canvas. */
	function undoExploreStep() {
		const step = exploreStack.pop();
		if (!step || !graphData) return;
		const removedNodes = new Set(step.nodeIds);
		const removedEdges = new Set(step.edgeIds);
		graphStore.setGraphData({
			nodes: graphData.nodes.filter((n) => !removedNodes.has(n.id)),
			edges: graphData.edges.filter((e) => !removedEdges.has(e.id)),
		});
		expandedNodes.delete(step.nodeId);
		relayoutToken += 1;
	}

	/** Drop every expansion step and keep only the originally loaded graph. */
	function resetExplore() {
		if (!graphData) return;
		const keptNodes: string[] = [];
		const keptEdges: string[] = [];
		for (const step of exploreStack) {
			for (const id of step.nodeIds) keptNodes.push(id);
			for (const id of step.edgeIds) keptEdges.push(id);
		}
		exploreStack.length = 0;
		if (keptNodes.length === 0 && keptEdges.length === 0) return;
		graphStore.setGraphData({
			nodes: graphData.nodes.filter((n) => !keptNodes.includes(n.id)),
			edges: graphData.edges.filter((e) => !keptEdges.includes(e.id)),
		});
		expandedNodes.clear();
		relayoutToken += 1;
	}

	function handleClearGraph() {
		graphStore.clearGraphData();
		graphStore.hideDetail();
		expandedNodes.clear();
		failedNodes.clear();
		exploreStack.length = 0;
		cyInstance?.elements().remove();
	}

	function handleFitToScreen() {
		cyInstance?.fit(undefined, 30);
	}

	function handleResetZoom() {
		if (!cyInstance) return;
		cyInstance.zoom(1);
		cyInstance.center();
	}

	/** Load a seed vertex and its first-ring neighbors as a fresh canvas. */
	async function expandSeed() {
		const vid = seedVid.trim();
		if (!vid) return;
		const space = get(schemaStore).currentSpace;
		if (!space) {
			notificationStore.warning('notification.selectSpaceFirst');
			return;
		}
		isExpanding = true;
		try {
			const detail = await graphService.vertices.get(vid, space);
			const tagName = Object.keys(detail.tags)[0] ?? 'unknown';
			const seedNode = {
				id: String(detail.vid),
				tag: tagName,
				properties: detail.tags[tagName] ?? {},
			};
			const neighbors = await graphService.vertices.getNeighbors(vid, space);
			const nodes = [
				seedNode,
				...neighbors.map((neighbor) => ({
					id: neighbor.vid,
					tag: neighbor.tag,
					properties: neighbor.properties,
				})),
			];
			const edges = neighbors.map((neighbor) => {
				const source = neighbor.direction === 'OUT' ? seedNode.id : neighbor.vid;
				const target = neighbor.direction === 'OUT' ? neighbor.vid : seedNode.id;
				return {
					id: makeEdgeId(
						source,
						target,
						neighbor.edge_type,
						neighbor.rank,
					),
					type: neighbor.edge_type,
					source,
					target,
					rank: neighbor.rank,
					properties: {},
				};
			});
			expandedNodes.clear();
			failedNodes.clear();
			exploreStack.length = 0;
			expandedNodes.add(seedNode.id);
			graphStore.clearGraphData();
			graphStore.setGraphData({ nodes, edges });
			relayoutToken += 1;
		} catch (err) {
			notificationStore.error(
				'notification.loadNeighborsFailed',
				undefined,
				err instanceof Error ? err.message : undefined,
			);
		} finally {
			isExpanding = false;
		}
	}

	function jumpToNode(id: string) {
		graphStore.selectNode(id);
		const node = graphData?.nodes.find((item) => item.id === id);
		if (!node) return;
		graphStore.showDetail(
			{ id: node.id, tag: node.tag || 'unknown', properties: node.properties },
			'node',
		);
		jumpToMatch(id);
	}

	function handleExportPng() {
		if (!cyInstance) return;
		const bg = getComputedStyle(document.documentElement)
			.getPropertyValue('--color-bg-white')
			.trim();
		const png = cyInstance.png({
			full: true,
			bg: bg || '#ffffff',
		});
		if (!png) return;
		const link = document.createElement('a');
		link.href = png;
		link.download = 'graph.png';
		link.click();
	}

	function handleExportJson() {
		if (!graphData) return;
		const blob = new Blob([JSON.stringify(graphData, null, 2)], {
			type: 'application/json',
		});
		const url = URL.createObjectURL(blob);
		const link = document.createElement('a');
		link.href = url;
		link.download = 'graph.json';
		link.click();
		URL.revokeObjectURL(url);
	}

	// Saved exploration scenes reuse the same canvas data; they are local
	// snapshots of the current exploration, not a new navigation entry.
	function persistScenes() {
		storage.set('graph.scenes', scenes.slice(-20));
	}

	function saveScene() {
		const name = sceneName.trim();
		if (!name || !graphData) return;
		scenes = [
			...scenes.filter((s) => s.name !== name),
			{
				name,
				savedAt: Date.now(),
				data: JSON.parse(JSON.stringify(graphData)) as GraphData,
			},
		].slice(-20);
		persistScenes();
		sceneName = '';
	}

	function loadScene(name: string) {
		const scene = scenes.find((s) => s.name === name);
		if (!scene) return;
		graphStore.setGraphData({
			nodes: scene.data.nodes ?? [],
			edges: scene.data.edges ?? [],
		});
		relayoutToken += 1;
	}

	function deleteScene(name: string) {
		scenes = scenes.filter((s) => s.name !== name);
		persistScenes();
	}
</script>

<div class={framed ? 'ui-page' : 'flex-1 min-h-0 flex flex-col gap-4'}>
	{#if seedExplorer}
		<div class="ui-card px-5 py-3 flex items-center gap-3 flex-wrap">
			<span class="text-sm font-medium text-ink whitespace-nowrap">
				{t('graph.seedLabel')}
			</span>
			<input
				type="text"
				class="ui-input ui-input-sm basis-56 shrink-0 font-mono"
				placeholder={t('graph.seedPlaceholder')}
				bind:value={seedVid}
				onkeydown={(event) => {
					if (event.key === 'Enter') void expandSeed();
				}}
				disabled={isExpanding}
			/>
			<button
				class="ui-btn ui-btn-primary ui-btn-sm whitespace-nowrap"
				onclick={expandSeed}
				disabled={isExpanding || !seedVid.trim()}
			>
				{isExpanding ? t('graph.expanding') : t('graph.expandSeed')}
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm whitespace-nowrap ml-auto"
				onclick={() => (nodeListOpen = !nodeListOpen)}
				disabled={!graphData}
			>
				{t('graph.nodeList')} ({graphData?.nodes.length ?? 0})
			</button>
		</div>
	{/if}
	<div class="ui-card px-5 py-3 flex items-center gap-3 flex-wrap">
		<h2
			class="ui-page-title text-base flex items-center gap-2 whitespace-nowrap"
		>
			<span><Link2 size={18} /></span>
			{t('graph.title')}
			{#if graphData}
				<span class="hidden lg:inline text-xs font-normal text-muted"
					>{t('graphPreview.summary', {
						nodes: graphData.nodes.length,
						edges: graphData.edges.length,
					})}</span
				>
			{/if}
			{#if isExpanding}
				<span class="text-xs font-normal text-info">{t('graph.expanding')}</span
				>
			{/if}
		</h2>
		<div class="flex items-center gap-2 ml-auto flex-wrap">
			<input
				type="text"
				class="ui-input ui-input-sm basis-44 md:basis-56 shrink-0"
				placeholder={t('graph.search')}
				value={searchQuery}
				oninput={(e) =>
					graphStore.setSearchQuery((e.target as HTMLInputElement).value)}
				disabled={!graphData}
			/>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm whitespace-nowrap"
				onclick={() => (filterPanelOpen = !filterPanelOpen)}
				disabled={!graphData}
			>
				{t('dataBrowser.filter')}
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm whitespace-nowrap"
				onclick={() => (stylePanelOpen = !stylePanelOpen)}
				disabled={!graphData}
			>
				{t('graph.style')}
			</button>
			<select
				class="ui-input ui-input-sm basis-32 shrink-0"
				aria-label={t('graph.layoutLabel')}
				value={layout}
				onchange={handleLayoutChange}
			>
				{#each layoutOptions as opt (opt.value)}
					<option value={opt.value}>{opt.label()}</option>
				{/each}
			</select>
			<div
				class="relative shrink-0"
				bind:this={exportMenuEl}
				onfocusout={handleExportFocusOut}
			>
				<button
					class="ui-btn ui-btn-ghost ui-btn-sm whitespace-nowrap"
					onclick={() => (exportOpen = !exportOpen)}
					aria-haspopup="menu"
					aria-expanded={exportOpen}
					disabled={!graphData}
				>
					{t('graph.export')} ▾
				</button>
				{#if exportOpen}
					<div
						class="absolute right-0 top-full mt-1 z-20 min-w-32 ui-card shadow-lg py-1"
						role="menu"
						tabindex="-1"
						aria-label={t('graph.export')}
						onkeydown={handleMenuKeydown}
					>
						<button
							class="ui-menu-item whitespace-nowrap"
							role="menuitem"
							onclick={() => {
								exportOpen = false;
								handleExportPng();
							}}
						>
							PNG
						</button>
						<button
							class="ui-menu-item whitespace-nowrap"
							role="menuitem"
							onclick={() => {
								exportOpen = false;
								handleExportJson();
							}}
						>
							JSON
						</button>
					</div>
				{/if}
			</div>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm whitespace-nowrap"
				onclick={() => (sceneOpen = !sceneOpen)}
			>
				{t('graph.scene')}
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={handleFitToScreen}
				disabled={!graphData}
				title={t('graph.fit')}
				aria-label={t('graph.fit')}
			>
				⛶
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={handleResetZoom}
				disabled={!graphData}
				title={t('graph.reset')}
				aria-label={t('graph.reset')}
			>
				⟲
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={undoExploreStep}
				disabled={!graphData || exploreStack.length === 0}
				title={t('graph.undoExpand')}
				aria-label={t('graph.undoExpand')}
			>
				<Undo2 size={16} />
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm"
				onclick={resetExplore}
				disabled={!graphData || exploreStack.length === 0}
				title={t('graph.resetExplore')}
				aria-label={t('graph.resetExplore')}
			>
				⌂
			</button>
			<button
				class="ui-btn ui-btn-ghost ui-btn-sm whitespace-nowrap"
				onclick={handleClearGraph}
				disabled={!graphData}
			>
				{t('common.clear')}
			</button>
		</div>
	</div>

	{#if filterPanelOpen && graphData}
		<div
			class="ui-card px-6 py-4 grid grid-cols-2 gap-4 max-h-48 overflow-y-auto"
		>
			<div>
				<h2 class="text-sm font-medium text-ink mb-2">
					{t('graph.filterTags')}
				</h2>
				<div class="flex flex-wrap gap-2">
					{#each Object.keys(nodeStyles) as tag (tag)}
						<button
							class="ui-chip {filterTags.has(tag) ? 'ui-chip-active' : ''}"
							aria-pressed={filterTags.has(tag)}
							onclick={() => graphStore.toggleFilterTag(tag)}
						>
							{tag}
						</button>
					{/each}
				</div>
			</div>
			<div>
				<h2 class="text-sm font-medium text-ink mb-2">
					{t('graph.filterEdgeTypes')}
				</h2>
				<div class="flex flex-wrap gap-2">
					{#each Object.keys(edgeStyles) as type (type)}
						<button
							class="ui-chip {filterEdgeTypes.has(type)
								? 'ui-chip-active'
								: ''}"
							aria-pressed={filterEdgeTypes.has(type)}
							onclick={() => graphStore.toggleFilterEdgeType(type)}
						>
							{type}
						</button>
					{/each}
				</div>
			</div>
			<div class="col-span-2 flex items-center gap-3">
				<label class="flex items-center gap-2 text-sm text-ink cursor-pointer">
					<input
						type="checkbox"
						checked={simplifiedMode}
						onchange={(e) =>
							graphStore.setSimplifiedMode(
								(e.target as HTMLInputElement).checked,
							)}
						class="cursor-pointer"
					/>
					{t('graph.simplifiedMode')}
				</label>
				<span class="text-xs text-muted">{t('graph.simplifiedModeHint')}</span>
				<button
					class="ml-auto px-3 py-1 text-xs text-muted hover:text-ink cursor-pointer"
					onclick={() => graphStore.clearFilters()}
				>
					{t('graph.clearFilters')}
				</button>
			</div>
		</div>
	{/if}

	{#if stylePanelOpen && graphData}
		<div
			class="ui-card px-6 py-4 grid grid-cols-2 gap-4 max-h-48 overflow-y-auto"
		>
			<div>
				<h2 class="text-sm font-medium text-ink mb-2">
					{t('graph.nodes')}
				</h2>
				{#each Object.entries(nodeStyles) as [tag, style] (tag)}
					<div class="flex items-center gap-2 mb-1 text-sm">
						<input
							type="color"
							value={style.color}
							oninput={(e) =>
								graphStore.setNodeStyle(tag, {
									color: (e.target as HTMLInputElement).value,
								})}
							class="w-8 h-6 cursor-pointer"
						/>
						<span class="text-ink font-mono text-xs">{tag}</span>
						<select
							class="ml-auto ui-input ui-input-sm max-w-28 truncate"
							value={style.labelProperty}
							onchange={(e) =>
								graphStore.setNodeStyle(tag, {
									labelProperty: (e.target as HTMLSelectElement).value,
								})}
						>
							<option value="id">id</option>
							{#each nodeLabelFields[tag] ?? [] as field (field)}
								<option value={field}>{field}</option>
							{/each}
						</select>
					</div>
				{/each}
			</div>
			<div>
				<h2 class="text-sm font-medium text-ink mb-2">
					{t('graph.edges')}
				</h2>
				{#each Object.entries(edgeStyles) as [type, style] (type)}
					<div class="flex items-center gap-2 mb-1 text-sm">
						<input
							type="color"
							value={style.color}
							oninput={(e) =>
								graphStore.setEdgeStyle(type, {
									color: (e.target as HTMLInputElement).value,
								})}
							class="w-8 h-6 cursor-pointer"
						/>
						<span class="text-ink font-mono text-xs">{type}</span>
						<select
							class="ml-auto ui-input ui-input-sm max-w-28 truncate"
							value={style.labelProperty}
							onchange={(e) =>
								graphStore.setEdgeStyle(type, {
									labelProperty: (e.target as HTMLSelectElement).value,
								})}
						>
							<option value="type">type</option>
							{#each edgeLabelFields[type] ?? [] as field (field)}
								<option value={field}>{field}</option>
							{/each}
						</select>
					</div>
				{/each}
			</div>
			<div class="col-span-2 border-t border-line pt-3 mt-2">
				<h2 class="text-sm font-medium text-ink mb-2">
					{t('graph.layoutLabel')}
				</h2>
				<div class="grid grid-cols-3 gap-3">
					<label class="flex flex-col gap-1 text-xs text-muted">
						{t('graph.nodeRepulsion')}
						<input
							type="number"
							class="ui-input ui-input-sm"
							value={layoutParams.nodeRepulsion}
							onchange={(e) =>
								graphStore.setLayoutParams({
									nodeRepulsion: Number((e.target as HTMLInputElement).value),
								})}
						/>
					</label>
					<label class="flex flex-col gap-1 text-xs text-muted">
						{t('graph.gravity')}
						<input
							type="number"
							step="0.01"
							class="ui-input ui-input-sm"
							value={layoutParams.gravity}
							onchange={(e) =>
								graphStore.setLayoutParams({
									gravity: Number((e.target as HTMLInputElement).value),
								})}
						/>
					</label>
					<label class="flex flex-col gap-1 text-xs text-muted">
						{t('graph.numIter')}
						<input
							type="number"
							class="ui-input ui-input-sm"
							value={layoutParams.numIter}
							onchange={(e) =>
								graphStore.setLayoutParams({
									numIter: Number((e.target as HTMLInputElement).value),
								})}
						/>
					</label>
				</div>
			</div>
		</div>
	{/if}

	{#if sceneOpen}
		<div class="ui-card px-6 py-4">
			<h2 class="text-sm font-medium text-ink mb-2">
				{t('graph.sceneTitle')}
			</h2>
			<p class="text-xs text-muted mb-3">{t('graph.sceneHint')}</p>
			<div class="flex gap-2 mb-3">
				<input
					type="text"
					class="ui-input ui-input-sm flex-1"
					placeholder={t('graph.sceneName')}
					bind:value={sceneName}
					disabled={!graphData}
				/>
				<button
					class="ui-btn ui-btn-primary ui-btn-sm"
					onclick={saveScene}
					disabled={!graphData || !sceneName.trim()}
				>
					{t('common.save')}
				</button>
			</div>
			{#if scenes.length === 0}
				<p class="text-xs text-muted">{t('graph.sceneEmpty')}</p>
			{:else}
				<ul class="space-y-1 max-h-40 overflow-y-auto">
					{#each scenes as scene (scene.name)}
						<li class="flex items-center gap-2 text-sm">
							<button
								class="ui-link text-xs font-mono"
								onclick={() => loadScene(scene.name)}
							>
								{scene.name}
							</button>
							<span class="text-xs text-muted">
								{scene.data.nodes.length}/{scene.data.edges.length}
							</span>
							<button
								class="ml-auto ui-link-danger text-xs"
								onclick={() => deleteScene(scene.name)}
							>
								{t('common.delete')}
							</button>
						</li>
					{/each}
				</ul>
			{/if}
		</div>
	{/if}

	<div class="flex-1 ui-card ui-card-flush flex overflow-hidden">
		<div class="flex-1 relative">
			{#if graphData}
				<CytoscapeCanvas
					bind:cyInstance
					data={graphData}
					{styleConfig}
					{layout}
					{isDark}
					zoom={storeZoom}
					{relayoutToken}
					{layoutParams}
					{hideLabels}
					onNodeTap={handleNodeTap}
					onEdgeTap={handleEdgeTap}
					onBackgroundTap={handleBackgroundTap}
					onZoom={(z) => graphStore.setZoom(z)}
				/>
				{#if searchMatches.items.length > 0}
					<nav
						class="absolute bottom-2 left-2 w-64 max-h-64 overflow-y-auto ui-card shadow-lg text-sm"
						aria-label={t('graph.matchList')}
					>
						<p
							class="px-3 py-2 text-xs font-medium text-ink border-b border-line sticky top-0 bg-surface"
						>
							{t('graph.matchCount', {
								count: searchMatches.total,
							})}
						</p>
						<ul>
							{#each searchMatches.items as match (match.id)}
								<li>
									<button
										type="button"
										class="w-full text-left px-3 py-2 hover:bg-hover transition-colors cursor-pointer"
										title={t('graph.jumpToMatch')}
										onclick={() => jumpToMatch(match.id)}
									>
										<span class="block truncate font-mono text-xs text-ink"
											>{match.id}</span
										>
										<span class="block truncate text-xs text-muted"
											>{match.tag}</span
										>
									</button>
								</li>
							{/each}
						</ul>
					</nav>
				{/if}
				{#if Object.keys(nodeStyles).length > 0}
					<div
						class="absolute top-2 right-2 flex flex-col gap-1 text-xs bg-surface/80 px-2 py-1 rounded-sm max-h-40 overflow-y-auto"
					>
						<span class="text-muted">{t('graph.legend')}</span>
						{#each Object.entries(nodeStyles) as [tag, style] (tag)}
							<span class="flex items-center gap-2 text-ink">
								<svg width="10" height="10" viewBox="0 0 10 10" aria-hidden="true">
									<circle cx="5" cy="5" r="5" fill={style.color} />
								</svg>
								{tag}
							</span>
						{/each}
					</div>
				{/if}
				<div
					class="absolute bottom-2 right-2 text-xs text-muted bg-surface/80 px-2 py-1 rounded-sm"
				>
					{t('graph.nodes')}: {graphData.nodes.length}/{nodeTotal} |
					{t('graph.edges')}: {graphData.edges.length}/{edgeTotal}
					{#if truncated}
						<span class="text-warning">({t('graph.truncated')})</span>
					{/if}
					| {t('graph.perfLayout')}: {layoutDuration.toFixed(0)}ms |
					{t('graph.perfSync')}:
					{syncDuration.toFixed(0)}ms
				</div>
			{:else if initError}
				<div class="absolute inset-0 flex items-center justify-center">
					<div class="text-center text-error">
						<p class="text-headline mb-3"><AlertTriangle size={40} /></p>
						<p class="font-medium">{t('graph.initError')}</p>
						<p class="text-sm mt-1">{initError}</p>
					</div>
				</div>
			{:else}
				<div class="absolute inset-0 flex items-center justify-center">
					<div class="text-center text-muted">
						<p class="text-headline mb-3"><Link2 size={40} /></p>
						<p class="font-medium">{t('graph.noData')}</p>
						<p class="text-sm mt-1">{t('graph.noDataHint')}</p>
					</div>
				</div>
			{/if}
		</div>

		{#if nodeListOpen && graphData}
			<nav
				class="w-64 border-l border-line p-4 overflow-y-auto flex-shrink-0"
				aria-label={t('graph.nodeList')}
			>
				<h2 class="text-sm font-semibold text-ink mb-2">
					{t('graph.nodeList')}
				</h2>
				{#if graphData.nodes.length === 0}
					<p class="text-xs text-muted">{t('graph.nodeListEmpty')}</p>
				{:else}
					<ul class="space-y-1">
						{#each graphData.nodes as node (node.id)}
							<li>
								<button
									type="button"
									class="w-full text-left px-2 py-1 rounded-sm hover:bg-hover cursor-pointer"
									onclick={() => jumpToNode(node.id)}
								>
									<span class="block truncate font-mono text-xs text-ink"
										>{node.id}</span
									>
									<span class="block truncate text-xs text-muted"
										>{node.tag}</span
									>
								</button>
							</li>
						{/each}
					</ul>
				{/if}
			</nav>
		{/if}

		{#if detailPanelVisible && detailData}
			<div class="w-80 border-l border-line p-5 overflow-y-auto flex-shrink-0">
				<div class="flex items-center justify-between mb-4">
					<h2 class="text-base font-semibold text-ink">
						{detailType === 'node'
							? t('graph.detailNode')
							: t('graph.detailEdge')}
					</h2>
					<IconButton
						onclick={() => graphStore.hideDetail()}
						label={t('common.close')}
						size={18}
					/>
				</div>
				<div class="space-y-3">
					{#each Object.entries(detailData) as [key, value] (key)}
						{#if key !== 'properties'}
							<div class="text-sm">
								<span class="text-muted block text-xs uppercase tracking-wide"
									>{key}</span
								>
								<span
									class="text-ink font-mono text-xs break-all {key === 'id'
										? 'ui-copyable'
										: ''}">{String(value)}</span
								>
							</div>
						{/if}
					{/each}
					{#if detailData.properties && Object.keys(detailData.properties).length > 0}
						<div class="mt-4 pt-4 border-t border-line">
							<h3 class="text-sm font-medium text-ink mb-2">
								{t('common.properties')}
							</h3>
							{#each Object.entries(detailData.properties) as [k, v] (k)}
								<div class="text-sm mb-2">
									<span class="text-muted block text-xs">{k}</span>
									<span class="text-ink font-mono text-xs break-all"
										>{typeof v === 'object'
											? JSON.stringify(v)
											: String(v)}</span
									>
								</div>
							{/each}
						</div>
					{/if}
					{#if detailType === 'node' && failedNodes.has(detailData.id)}
						<div class="mt-4 pt-4 border-t border-line">
							<button
								class="w-full ui-btn ui-btn-ghost"
								onclick={() => retryExpand(detailData.id)}
							>
								{t('graph.retryExpand')}
							</button>
						</div>
					{/if}
				</div>
			</div>
		{/if}
	</div>
</div>
