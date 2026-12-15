<script lang="ts">
	import { onMount } from 'svelte';
	import { t } from '$i18n';
	import {
		RefreshCw,
		Search,
		Package,
		ArrowLeftRight,
		VectorSquare,
		FileSearch,
		Plus,
	} from '@lucide/svelte';
	import { get, fromStore } from 'svelte/store';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { SvelteSet } from 'svelte/reactivity';
	import { dataBrowserStore } from '$stores/dataBrowser';
	import { notificationStore } from '$stores/notification';
	import { graphStore } from '$stores/graph';
	import { schemaStore } from '$stores/schema';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import { dataBrowserService } from '$services/dataBrowser';
	import {
		buildEdgeDelete,
		buildEdgeInsert,
		buildEdgeUpdate,
		buildVertexDelete,
		buildVertexInsert,
		buildVertexUpdate,
	} from '$utils/cypherTemplates';
	import PageSkeleton from '$components/common/PageSkeleton.svelte';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import Modal from '$components/common/Modal.svelte';
	import StatisticsPanel from '$components/business/dataBrowser/StatisticsPanel.svelte';
	import DetailModal from '$components/business/dataBrowser/DetailModal.svelte';
	import EntityTable from '$components/business/dataBrowser/EntityTable.svelte';
	import FilterPanel from '$components/business/FilterPanel.svelte';
	import VectorSearchPanel from '$components/business/VectorSearchPanel.svelte';
	import FulltextSearchPanel from '$components/business/FulltextSearchPanel.svelte';
	import type { DataBrowserTab } from '$types/dataBrowser';
	import EditPreviewModal from '$components/business/EditPreviewModal.svelte';
	import type { VertexData, EdgeData } from '$types/dataBrowser';
	import { parseDataBrowserTab, retrievalHitId } from '$utils/dataBrowserTab';
	import { readInt, writeQuery } from '$utils/queryState';
	import { DATA_BROWSER_PAGE_SIZE } from '$config/pagination';
	import { copyToClipboard } from '$utils/function';
	import { queryService } from '$services/query';

	const schemaState = fromStore(schemaStore);
	const browserState = fromStore(dataBrowserStore);
	// Store-owned state is read through fromStore: the store is the single
	// source of truth and this page only writes back through its setters.
	const currentSpace = $derived(schemaState.current.currentSpace);
	const tags = $derived(schemaState.current.tags);
	const edgeTypes = $derived(schemaState.current.edgeTypes);
	const activeTab = $derived(browserState.current.activeTab);
	const selectedTag = $derived(browserState.current.selectedTag);
	const selectedEdgeType = $derived(browserState.current.selectedEdgeType);
	const vertices = $derived(browserState.current.vertices);
	const edges = $derived(browserState.current.edges);
	const vertexTotal = $derived(browserState.current.vertexTotal);
	const edgeTotal = $derived(browserState.current.edgeTotal);
	const vertexPage = $derived(browserState.current.vertexPage);
	const edgePage = $derived(browserState.current.edgePage);
	const vertexPageSize = $derived(browserState.current.vertexPageSize);
	const edgePageSize = $derived(browserState.current.edgePageSize);
	const loading = $derived(browserState.current.loading);
	const error = $derived(browserState.current.error);
	const statistics = $derived(browserState.current.statistics);
	const filterPanelVisible = $derived(browserState.current.filterPanelVisible);
	const detailModalVisible = $derived(browserState.current.detailModalVisible);
	const detailData = $derived(browserState.current.detailData);
	const detailType = $derived(browserState.current.detailType);

	let vertexProperties = $state<string[]>([]);
	let edgeProperties = $state<string[]>([]);
	let pageInitialized = $state(false);

	// Fetch the tag list whenever the space changes (including the initial one).
	$effect(() => {
		if (currentSpace) schemaStore.fetchTags(currentSpace);
	});

	// Restore the list window from the address bar. The store outlives
	// navigation, so this also resets the window when the page is revisited;
	// the page size is applied first because it resets the page.
	{
		const url = page.url;
		dataBrowserStore.setVertexPageSize(
			readInt(url, 'vpageSize', DATA_BROWSER_PAGE_SIZE),
		);
		dataBrowserStore.setEdgePageSize(
			readInt(url, 'epageSize', DATA_BROWSER_PAGE_SIZE),
		);
		dataBrowserStore.setVertexPage(readInt(url, 'vpage', 1));
		dataBrowserStore.setEdgePage(readInt(url, 'epage', 1));
	}

	// Keep the address bar in step with the visible window.
	$effect(() => {
		const next = writeQuery(page.url, {
			vpage: vertexPage > 1 ? String(vertexPage) : null,
			epage: edgePage > 1 ? String(edgePage) : null,
			vpageSize:
				vertexPageSize === DATA_BROWSER_PAGE_SIZE ? null : String(vertexPageSize),
			epageSize:
				edgePageSize === DATA_BROWSER_PAGE_SIZE ? null : String(edgePageSize),
		});
		if (next.search === page.url.search) return;
		void goto(`?${next.searchParams.toString()}`, {
			replace: true,
			reset: false,
		});
	});

	onMount(() => {
		const initial = parseDataBrowserTab(page.url.searchParams.get('tab'));
		if (initial !== activeTab) dataBrowserStore.setActiveTab(initial);
		pageInitialized = true;
	});

	async function loadVertices() {
		if (!currentSpace || !selectedTag) return;
		dataBrowserStore.setLoading(true);
		dataBrowserStore.setError(null);
		try {
			const activeFilters = get(dataBrowserStore).filters;
			const response = await dataBrowserService.getVertices(
				currentSpace,
				selectedTag,
				vertexPage,
				vertexPageSize,
				{ field: 'id', order: 'asc' },
				activeFilters,
			);
			dataBrowserStore.setVertices(response.data, response.total);
			if (response.data.length > 0)
				vertexProperties = Object.keys(response.data[0].properties);
		} catch (err) {
			dataBrowserStore.setError(
				err instanceof Error
					? err.message
					: t('notification.loadVerticesFailed'),
			);
		} finally {
			dataBrowserStore.setLoading(false);
		}
	}

	async function loadEdges() {
		if (!currentSpace || !selectedEdgeType) return;
		dataBrowserStore.setLoading(true);
		dataBrowserStore.setError(null);
		try {
			const activeFilters = get(dataBrowserStore).filters;
			const response = await dataBrowserService.getEdges(
				currentSpace,
				selectedEdgeType,
				edgePage,
				edgePageSize,
				{ field: 'id', order: 'asc' },
				activeFilters,
			);
			dataBrowserStore.setEdges(response.data, response.total);
			if (response.data.length > 0)
				edgeProperties = Object.keys(response.data[0].properties);
		} catch (err) {
			dataBrowserStore.setError(
				err instanceof Error ? err.message : t('notification.loadEdgesFailed'),
			);
		} finally {
			dataBrowserStore.setLoading(false);
		}
	}

	function applyFilters() {
		if (activeTab === 'vertices') {
			dataBrowserStore.setVertexPage(1);
			loadVertices();
		} else {
			dataBrowserStore.setEdgePage(1);
			loadEdges();
		}
	}

	async function loadStatistics() {
		if (!currentSpace) return;
		try {
			const stats = await dataBrowserService.getStatistics(currentSpace);
			dataBrowserStore.setStatistics(stats);
		} catch (err) {
			notificationStore.error(
				'notification.loadStatsFailed',
				undefined,
				err instanceof Error ? err.message : undefined,
			);
		}
	}

	function handleTagChange(e: Event) {
		const val = (e.target as HTMLSelectElement).value || null;
		dataBrowserStore.setSelectedTag(val);
		if (val && currentSpace) loadVertices();
	}

	function handleEdgeTypeChange(e: Event) {
		const val = (e.target as HTMLSelectElement).value || null;
		dataBrowserStore.setSelectedEdgeType(val);
		if (val && currentSpace) loadEdges();
	}

	function handleTabChange(tab: DataBrowserTab) {
		dataBrowserStore.setActiveTab(tab);
		goto(`?tab=${tab}`, { replace: true, reset: false });
		if (tab === 'vertices' && currentSpace) {
			schemaStore.fetchTags(currentSpace);
			if (selectedTag) loadVertices();
		}
		if (tab === 'edges' && currentSpace) {
			schemaStore.fetchEdgeTypes(currentSpace);
			if (selectedEdgeType) loadEdges();
		}
	}

	function showDetail(data: VertexData | EdgeData, type: 'vertex' | 'edge') {
		dataBrowserStore.showDetail(data, type);
	}

	async function copyText(value: string) {
		await copyToClipboard(value);
	}

	// --- Edit preview with optimistic conflict protection ---

	type EditTarget =
		{ kind: 'vertex'; data: VertexData } | { kind: 'edge'; data: EdgeData };

	let editOpen = $state(false);
	let editTarget = $state<EditTarget | null>(null);
	let editOriginalProps = $state<Record<string, unknown>>({});
	let editedProps = $state<Record<string, unknown>>({});
	let editBusy = $state(false);
	let editError = $state<string | null>(null);
	let editDone = $state(false);
	let conflictState = $state<'none' | 'detected'>('none');

	function editStatement(props: Record<string, unknown>): string {
		if (!editTarget) return '';
		if (editTarget.kind === 'vertex') {
			return buildVertexUpdate(String(editTarget.data.id), props);
		}
		const e = editTarget.data as EdgeData;
		return buildEdgeUpdate(
			e.type ?? 'unknown',
			String(e.src),
			String(e.dst),
			e.rank ?? 0,
			props,
		);
	}

	function openEdit(data: VertexData | EdgeData, kind: 'vertex' | 'edge') {
		const props = { ...(data.properties ?? {}) };
		editTarget =
			kind === 'vertex'
				? { kind, data: data as VertexData }
				: { kind, data: data as EdgeData };
		editOriginalProps = { ...props };
		editedProps = props;
		editOpen = true;
		editError = null;
		editDone = false;
		conflictState = 'none';
	}

	function closeEdit() {
		editOpen = false;
		editTarget = null;
	}

	async function refreshTarget(): Promise<Record<string, unknown> | null> {
		// Re-read the row being edited so a concurrent change can be detected
		// before the update statement is submitted.
		if (!currentSpace || !editTarget) return null;
		try {
			if (editTarget.kind === 'vertex') {
				const tag = (editTarget.data as VertexData).tag ?? '';
				const resp = await dataBrowserService.getVertices(
					currentSpace,
					tag,
					1,
					1,
					{ field: 'id', order: 'asc' },
					{
						conditions: [
							{
								property: 'id',
								operator: 'eq',
								value: String(editTarget.data.id),
							},
						],
						logic: 'AND',
					},
				);
				return resp.data[0]?.properties ?? null;
			}
			const e = editTarget.data as EdgeData;
			const resp = await dataBrowserService.getEdges(
				currentSpace,
				e.type ?? '',
				1,
				1,
				{ field: 'id', order: 'asc' },
				{
					conditions: [{ property: 'id', operator: 'eq', value: String(e.id) }],
					logic: 'AND',
				},
			);
			return resp.data[0]?.properties ?? null;
		} catch {
			// Refresh failure must not block the edit; the server still rejects
			// invalid statements, so proceed without conflict detection.
			return null;
		}
	}

	async function confirmEdit(rebase = false) {
		if (!editTarget || editBusy) return;
		editBusy = true;
		editError = null;
		try {
			if (!editDone) {
				const latest = await refreshTarget();
				if (
					latest !== null &&
					JSON.stringify(latest) !== JSON.stringify(editOriginalProps) &&
					!rebase
				) {
					// Someone else changed the row; surface both sides and stop.
					conflictState = 'detected';
					editOriginalProps = { ...latest };
					return;
				}
				conflictState = 'none';
				const outcome = await queryService.execute({
					query: editStatement(editedProps),
				});
				if (!outcome.success) {
					editError = outcome.error?.message ?? t('errors.executeQuery');
					return;
				}
				editDone = true;
				editOriginalProps = { ...editedProps };
				if (editTarget.kind === 'vertex') loadVertices();
				else loadEdges();
			} else {
				// Rebase mode: the user keeps editing from the latest values and
				// submits a fresh statement on the next confirm.
				editDone = false;
				conflictState = 'none';
			}
		} finally {
			editBusy = false;
		}
	}

	// --- Delete protection ---

	let deleteConfirm = $state<{
		kind: 'vertex' | 'edge';
		statement: string;
		edgeCount: number | null;
	} | null>(null);
	let deleteBusy = $state(false);
	let deleteError = $state<string | null>(null);

	async function requestDelete(
		data: VertexData | EdgeData,
		kind: 'vertex' | 'edge',
	) {
		const statement =
			kind === 'vertex'
				? buildVertexDelete(String(data.id))
				: buildEdgeDelete(
						(data as EdgeData).type ?? 'unknown',
						String((data as EdgeData).src),
						String((data as EdgeData).dst),
						(data as EdgeData).rank ?? 0,
					);
		// Vertex deletion cascades to linked edges, so count them first.
		let edgeCount: number | null = null;
		if (kind === 'vertex' && currentSpace) {
			try {
				const v = data as VertexData;
				for (const et of edgeTypes) {
					const resp = await dataBrowserService.getEdges(
						currentSpace,
						et.name,
						1,
						1,
						{ field: 'id', order: 'asc' },
						{
							conditions: [
								{ property: 'src', operator: 'eq', value: String(v.id) },
							],
							logic: 'OR',
						},
					);
					edgeCount = (edgeCount ?? 0) + resp.total;
				}
			} catch {
				edgeCount = null;
			}
		}
		deleteConfirm = { kind, statement, edgeCount };
		deleteError = null;
	}

	async function confirmDelete() {
		if (!deleteConfirm || deleteBusy) return;
		const kind = deleteConfirm.kind;
		deleteBusy = true;
		deleteError = null;
		try {
			const outcome = await queryService.execute({
				query: deleteConfirm.statement,
			});
			if (!outcome.success) {
				deleteError = outcome.error?.message ?? t('errors.executeQuery');
				return;
			}
			deleteConfirm = null;
			if (kind === 'vertex') loadVertices();
			else if (activeTab === 'vertices') loadVertices();
			else loadEdges();
		} finally {
			deleteBusy = false;
		}
	}

	// --- Batch delete ---

	let selectedIds = new SvelteSet<string>();
	let batchBusy = $state(false);
	let batchMessage = $state<string | null>(null);
	let batchError = $state<string | null>(null);

	// Pending confirmation; the dialog owns the decision, the action runs only
	// after explicit confirmation.
	let pendingConfirm = $state<{
		title: string;
		message: string;
		run: () => Promise<void>;
	} | null>(null);

	async function confirmPending() {
		const pending = pendingConfirm;
		pendingConfirm = null;
		if (pending) await pending.run();
	}

	function toggleSelect(id: string) {
		if (selectedIds.has(id)) selectedIds.delete(id);
		else selectedIds.add(id);
	}

	function clearSelection() {
		selectedIds.clear();
		batchMessage = null;
		batchError = null;
	}

	async function batchDelete() {
		const count = selectedIds.size;
		if (count === 0 || batchBusy) return;
		pendingConfirm = {
			title: t('dataBrowser.batch.deleteSelected'),
			message: t('dataBrowser.batch.confirmDelete', { count }),
			run: runBatchDelete,
		};
	}

	async function runBatchDelete() {
		batchBusy = true;
		batchError = null;
		batchMessage = null;
		try {
			const statements: string[] = [];
			if (activeTab === 'vertices') {
				for (const v of vertices) {
					if (selectedIds.has(String(v.id)))
						statements.push(buildVertexDelete(String(v.id)));
				}
			} else {
				for (const e of edges) {
					if (selectedIds.has(String(e.id)))
						statements.push(
							buildEdgeDelete(
								e.type ?? 'unknown',
								String(e.src),
								String(e.dst),
								e.rank ?? 0,
							),
						);
				}
			}
			const script = statements.join(';\n');
			const outcome = await queryService.executeBatch(script);
			const failed = outcome.results.filter((r) => !r.success);
			const ok = outcome.results.length - failed.length;
			batchMessage = t('dataBrowser.batch.done', { ok, failed: failed.length });
			if (failed.length > 0) {
				const first = outcome.results.findIndex((r) => !r.success);
				batchError = t('dataBrowser.batch.failedAt', {
					index: first + 1,
					message: failed[0].error?.message ?? '',
				});
			}
			selectedIds.clear();
			if (activeTab === 'vertices') loadVertices();
			else loadEdges();
		} catch (err) {
			batchError =
				err instanceof Error ? err.message : t('errors.executeBatch');
		} finally {
			batchBusy = false;
		}
	}

	// --- Create form with statement preview and confirm ---

	let createOpen = $state(false);
	let createVid = $state('');
	let createSrc = $state('');
	let createDst = $state('');
	let createRank = $state(0);
	let createTag = $state('');
	let createEdgeType = $state('');
	let createPropsText = $state('{}');
	let createBusy = $state(false);
	let createError = $state<string | null>(null);

	const createKind = $derived<'vertex' | 'edge'>(
		activeTab === 'edges' ? 'edge' : 'vertex',
	);

	function parseCreateProps(): Record<string, unknown> | null {
		try {
			const parsed: unknown = JSON.parse(createPropsText.trim() || '{}');
			if (
				parsed !== null &&
				typeof parsed === 'object' &&
				!Array.isArray(parsed)
			) {
				return parsed as Record<string, unknown>;
			}
			return null;
		} catch {
			return null;
		}
	}

	// Statement preview for the create form; empty when inputs are invalid.
	const createStatement = $derived.by(() => {
		const props = parseCreateProps();
		if (props === null) return '';
		if (createKind === 'vertex') {
			const tag = createTag || selectedTag || '';
			if (!createVid.trim() || !tag) return '';
			return buildVertexInsert(createVid.trim(), tag, props);
		}
		const type = createEdgeType || selectedEdgeType || '';
		if (!createSrc.trim() || !createDst.trim() || !type) return '';
		return buildEdgeInsert(
			type,
			createSrc.trim(),
			createDst.trim(),
			createRank,
			props,
		);
	});

	function openCreate() {
		createVid = '';
		createSrc = '';
		createDst = '';
		createRank = 0;
		createTag = selectedTag ?? '';
		createEdgeType = selectedEdgeType ?? '';
		createPropsText = '{}';
		createError = null;
		createOpen = true;
	}

	function closeCreate() {
		createOpen = false;
		createError = null;
	}

	async function confirmCreate() {
		if (createBusy || !createStatement) return;
		createBusy = true;
		createError = null;
		try {
			const outcome = await queryService.execute({ query: createStatement });
			if (!outcome.success) {
				createError = outcome.error?.message ?? t('errors.executeQuery');
				return;
			}
			createOpen = false;
			if (createKind === 'vertex') loadVertices();
			else loadEdges();
		} finally {
			createBusy = false;
		}
	}

	function viewInGraph(data: VertexData | EdgeData, type: 'vertex' | 'edge') {
		if (type === 'vertex') {
			const v = data as VertexData;
			graphStore.mergeGraphData({
				nodes: [
					{
						id: String(v.id),
						tag: v.tag ?? 'unknown',
						properties: v.properties ?? {},
					},
				],
				edges: [],
			});
		} else {
			const e = data as EdgeData;
			const src = String(e.src);
			const dst = String(e.dst);
			graphStore.mergeGraphData({
				nodes: [
					{ id: src, tag: 'unknown', properties: {} },
					{ id: dst, tag: 'unknown', properties: {} },
				],
				edges: [
					{
						id: String(e.id),
						type: e.type ?? 'unknown',
						source: src,
						target: dst,
						rank: e.rank ?? 0,
						properties: e.properties ?? {},
					},
				],
			});
		}
		graphStore.openWorkbench();
		goto('/console');
	}

	function viewRetrievalHitInGraph(row: Record<string, unknown>) {
		const id = retrievalHitId(row);
		if (!id || !currentSpace) {
			notificationStore.error('dataBrowser.retrieval.noHitId');
			return;
		}
		graphStore.mergeGraphData({
			nodes: [{ id, tag: 'unknown', properties: { ...row } }],
			edges: [],
		});
		graphStore.selectNode(id);
		graphStore.openWorkbench();
		goto('/console');
	}
</script>

{#if !pageInitialized}
	<PageSkeleton />
{:else if currentSpace}
	<div class="ui-page">
		<PageHeader title={t('sidebar.dataBrowser')}>
			<button class="ui-btn ui-btn-ghost ui-btn-sm" onclick={loadStatistics}>
				<RefreshCw size={16} />
				{t('common.refresh')}
			</button>
			{#if activeTab === 'vertices' || activeTab === 'edges'}
				<button
					class="ui-chip {filterPanelVisible ? 'ui-chip-active' : ''}"
					onclick={() => dataBrowserStore.toggleFilterPanel()}
				>
					<Search size={16} />
					{t('dataBrowser.filter')}
				</button>
				<button class="ui-btn ui-btn-primary ui-btn-sm" onclick={openCreate}>
					<Plus size={16} />
					{t('common.create')}
				</button>
			{/if}
		</PageHeader>

		{#if filterPanelVisible && (activeTab === 'vertices' || activeTab === 'edges')}
			<FilterPanel {activeTab} onApply={applyFilters} />
		{/if}

		{#if error}
			<div class="ui-alert ui-alert-error text-sm">
				{error}
			</div>
		{/if}

		{#if selectedIds.size > 0 && (activeTab === 'vertices' || activeTab === 'edges')}
			<div class="ui-alert ui-alert-info flex items-center gap-3 text-sm">
				<span class="text-info">
					{t('dataBrowser.batch.selected', { count: selectedIds.size })}
				</span>
				<button
					class="ui-btn ui-btn-danger ui-btn-sm"
					disabled={batchBusy}
					onclick={batchDelete}
				>
					{t('dataBrowser.batch.deleteSelected')}
				</button>
				<button class="ui-btn ui-btn-ghost ui-btn-sm" onclick={clearSelection}>
					{t('common.clear')}
				</button>
			</div>
		{/if}
		{#if batchMessage}
			<div class="ui-alert ui-alert-ok text-sm">
				{batchMessage}
				{#if batchError}
					<div class="mt-1 text-error text-xs">
						{batchError}
					</div>
				{/if}
			</div>
		{/if}

		<div
			class="flex-1 ui-card ui-card-flush overflow-hidden flex flex-col xl:flex-row"
		>
			<div class="flex-1 flex flex-col overflow-hidden">
				<div class="flex border-b border-line overflow-x-auto">
					<button
						class="ui-tab {activeTab === 'vertices' ? 'ui-tab-active' : ''}"
						onclick={() => handleTabChange('vertices')}
					>
						<Package size={16} />
						{t('dataBrowser.vertices')}
					</button>
					<button
						class="ui-tab {activeTab === 'edges' ? 'ui-tab-active' : ''}"
						onclick={() => handleTabChange('edges')}
					>
						<ArrowLeftRight size={16} />
						{t('sidebar.edges')}
					</button>
					<button
						class="ui-tab {activeTab === 'vector' ? 'ui-tab-active' : ''}"
						onclick={() => handleTabChange('vector')}
					>
						<VectorSquare size={16} />
						{t('dataBrowser.vectorTab')}
					</button>
					<button
						class="ui-tab {activeTab === 'fulltext' ? 'ui-tab-active' : ''}"
						onclick={() => handleTabChange('fulltext')}
					>
						<FileSearch size={16} />
						{t('dataBrowser.fulltextTab')}
					</button>
				</div>

				<div class="p-5 flex-1 overflow-auto">
					{#if activeTab === 'vector'}
						<VectorSearchPanel
							{currentSpace}
							onViewInGraph={viewRetrievalHitInGraph}
						/>
					{:else if activeTab === 'fulltext'}
						<FulltextSearchPanel
							{currentSpace}
							onViewInGraph={viewRetrievalHitInGraph}
						/>
					{:else if activeTab === 'vertices'}
						<EntityTable
							filterOptions={tags.map((tg) => tg.name)}
							filterLabel={t('dataBrowser.selectTag')}
							selectedFilter={selectedTag}
							onFilterChange={handleTagChange}
							{loading}
							rows={vertices}
							columns={[{ header: t('sidebar.tags'), value: (v) => v.tag }]}
							properties={vertexProperties}
							total={vertexTotal}
							page={vertexPage}
							pageSize={vertexPageSize}
							{selectedIds}
							icon={Package}
							emptyNoSelection={t('dataBrowser.selectTag')}
							emptyFiltered={t('schema.noTags')}
							emptyHint={t('dataBrowser.emptyHint')}
							onToggleSelect={toggleSelect}
							onViewDetail={(v) => showDetail(v, 'vertex')}
							onViewInGraph={(v) => viewInGraph(v, 'vertex')}
							onCopyId={(v) => copyText(String(v.id))}
							onEdit={(v) => openEdit(v, 'vertex')}
							onDelete={(v) => requestDelete(v, 'vertex')}
							onPageChange={(next) => {
								dataBrowserStore.setVertexPage(next);
								loadVertices();
							}}
							onPageSizeChange={(size) => {
								dataBrowserStore.setVertexPageSize(size);
								loadVertices();
							}}
						/>
					{:else}
						<EntityTable
							filterOptions={edgeTypes.map((et) => et.name)}
							filterLabel={t('dataBrowser.selectEdgeType')}
							selectedFilter={selectedEdgeType}
							onFilterChange={handleEdgeTypeChange}
							{loading}
							rows={edges}
							columns={[
								{ header: t('common.type'), value: (e) => e.type },
								{
									header: t('dataBrowser.source'),
									value: (e) => e.src,
									mono: true,
								},
								{
									header: t('dataBrowser.target'),
									value: (e) => e.dst,
									mono: true,
								},
								{ header: t('dataBrowser.rank'), value: (e) => e.rank },
							]}
							properties={edgeProperties}
							total={edgeTotal}
							page={edgePage}
							pageSize={edgePageSize}
							{selectedIds}
							icon={ArrowLeftRight}
							emptyNoSelection={t('dataBrowser.selectEdgeType')}
							emptyFiltered={t('schema.noEdges')}
							emptyHint={t('dataBrowser.emptyHint')}
							onToggleSelect={toggleSelect}
							onViewDetail={(e) => showDetail(e, 'edge')}
							onViewInGraph={(e) => viewInGraph(e, 'edge')}
							onCopyId={(e) => copyText(String(e.src))}
							onEdit={(e) => openEdit(e, 'edge')}
							onDelete={(e) => requestDelete(e, 'edge')}
							onPageChange={(next) => {
								dataBrowserStore.setEdgePage(next);
								loadEdges();
							}}
							onPageSizeChange={(size) => {
								dataBrowserStore.setEdgePageSize(size);
								loadEdges();
							}}
						/>
					{/if}
				</div>
			</div>

			<!-- Statistics Panel -->
			<StatisticsPanel {statistics} />
		</div>
	</div>
{:else if schemaState.current.isLoadingSpaces}
	<div class="ui-card p-8 text-center">
		<p class="text-muted">
			{t('common.loading')}
		</p>
	</div>
{:else}
	<div class="ui-card p-8 text-center">
		<p class="text-muted">
			{t('dataBrowser.selectSpace')}
		</p>
	</div>
{/if}

<!-- Detail Modal -->
{#if detailModalVisible && detailData}
	<DetailModal {detailData} {detailType} />
{/if}

<!-- Edit Preview Modal -->
<EditPreviewModal
	open={editOpen && conflictState === 'none'}
	title={editTarget?.kind === 'vertex'
		? t('dataBrowser.edit.titleVertex')
		: t('dataBrowser.edit.titleEdge')}
	original={editOriginalProps}
	edited={editedProps}
	statement={editStatement(editedProps)}
	busy={editBusy}
	errorMessage={editError}
	onConfirm={() => confirmEdit(false)}
	onClose={closeEdit}
	onEditedChange={(values) => (editedProps = values)}
/>

<Modal
	open={editOpen && conflictState === 'detected'}
	title={t('dataBrowser.edit.changed')}
	onClose={() => (conflictState = 'none')}
	size="lg"
>
	<p class="text-sm text-muted mb-3">
		{t('dataBrowser.edit.conflict')}
	</p>
	<div class="space-y-1">
		{#each Object.keys(editOriginalProps) as key (key)}
			<div class="text-xs flex gap-2 font-mono">
				<span class="text-muted w-24 truncate">{key}</span>
				<span class="text-ink flex-1 truncate"
					>{String(editOriginalProps[key] ?? '')}</span
				>
				<span class="text-warning flex-1 truncate"
					>{String(editedProps[key] ?? '')}</span
				>
			</div>
		{/each}
	</div>
	{#snippet footer()}
		<button class="ui-btn ui-btn-ghost" onclick={closeEdit}
			>{t('dataBrowser.edit.conflictDiscard')}</button
		>
		<button
			class="ui-btn ui-btn-primary"
			disabled={editBusy}
			onclick={() => confirmEdit(true)}
		>
			{t('dataBrowser.edit.conflictRebase')}
		</button>
	{/snippet}
</Modal>

<Modal
	open={createOpen}
	title={createKind === 'vertex'
		? t('dataBrowser.create.titleVertex')
		: t('dataBrowser.create.titleEdge')}
	onClose={closeCreate}
	size="lg"
>
	<div class="space-y-3 text-sm">
		{#if createKind === 'vertex'}
			<label class="ui-field">
				{t('dataBrowser.create.tag')}
				<select class="ui-input ui-input-sm font-mono" bind:value={createTag}>
					<option value="">-- {t('common.select')} --</option>
					{#each tags as tag (tag.name)}
						<option value={tag.name}>{tag.name}</option>
					{/each}
				</select>
			</label>
			<label class="ui-field">
				{t('dataBrowser.create.vid')}
				<input class="ui-input ui-input-sm font-mono" bind:value={createVid} />
			</label>
		{:else}
			<label class="ui-field">
				{t('dataBrowser.create.edgeType')}
				<select
					class="ui-input ui-input-sm font-mono"
					bind:value={createEdgeType}
				>
					<option value="">-- {t('common.select')} --</option>
					{#each edgeTypes as et (et.name)}
						<option value={et.name}>{et.name}</option>
					{/each}
				</select>
			</label>
			<div class="grid grid-cols-2 gap-2">
				<label class="ui-field">
					{t('dataBrowser.source')}
					<input
						class="ui-input ui-input-sm font-mono"
						bind:value={createSrc}
					/>
				</label>
				<label class="ui-field">
					{t('dataBrowser.target')}
					<input
						class="ui-input ui-input-sm font-mono"
						bind:value={createDst}
					/>
				</label>
			</div>
			<label class="ui-field">
				{t('dataBrowser.rank')}
				<input
					type="number"
					class="ui-input ui-input-sm font-mono"
					bind:value={createRank}
				/>
			</label>
		{/if}
		<label class="ui-field">
			{t('dataBrowser.create.properties')}
			<textarea
				rows="3"
				class="ui-input ui-input-sm font-mono"
				bind:value={createPropsText}></textarea>
			<span class="text-xs text-muted"
				>{t('dataBrowser.create.propertiesHint')}</span
			>
		</label>
		<div>
			<p class="text-xs font-medium text-muted mb-1">
				{t('dataBrowser.edit.statement')}
			</p>
			{#if createStatement}
				<pre
					class="ui-pre ui-pre-sm whitespace-pre-wrap">{createStatement}</pre>
			{:else}
				<p class="text-xs text-warning">
					{t('dataBrowser.create.invalidInput')}
				</p>
			{/if}
		</div>
		{#if createError}
			<div class="ui-alert ui-alert-error text-sm">{createError}</div>
		{/if}
	</div>
	{#snippet footer()}
		<button class="ui-btn ui-btn-ghost" onclick={closeCreate}>
			{t('common.cancel')}
		</button>
		<button
			class="ui-btn ui-btn-primary"
			disabled={createBusy || !createStatement}
			onclick={confirmCreate}
		>
			{createBusy ? t('console.executing') : t('common.create')}
		</button>
	{/snippet}
</Modal>

{#if deleteConfirm}
	<Modal
		title={t('common.delete')}
		onClose={() => (deleteConfirm = null)}
		size="md"
	>
		<p class="text-sm text-muted">
			{t('dataBrowser.delete.confirm', {
				kind:
					deleteConfirm.kind === 'vertex'
						? t('dataBrowser.vertices')
						: t('sidebar.edges'),
			})}
		</p>
		{#if deleteConfirm.kind === 'vertex' && deleteConfirm.edgeCount !== null && deleteConfirm.edgeCount > 0}
			<p class="text-sm text-warning mt-2">
				{t('dataBrowser.delete.vertexWithEdges', {
					count: deleteConfirm.edgeCount,
				})}
			</p>
		{/if}
		<pre
			class="ui-pre ui-pre-sm whitespace-pre-wrap mt-3">{deleteConfirm.statement}</pre>
		{#if deleteError}
			<div class="ui-alert ui-alert-error mt-3">
				{deleteError}
			</div>
		{/if}
		{#snippet footer()}
			<button class="ui-btn ui-btn-ghost" onclick={() => (deleteConfirm = null)}
				>{t('common.cancel')}</button
			>
			<button
				class="ui-btn ui-btn-danger"
				disabled={deleteBusy}
				onclick={confirmDelete}
			>
				{deleteBusy ? t('console.executing') : t('common.delete')}
			</button>
		{/snippet}
	</Modal>
{/if}

<ConfirmDialog
	open={pendingConfirm !== null}
	title={pendingConfirm?.title ?? ''}
	message={pendingConfirm?.message ?? ''}
	danger
	busy={batchBusy}
	onConfirm={confirmPending}
	onClose={() => (pendingConfirm = null)}
/>
