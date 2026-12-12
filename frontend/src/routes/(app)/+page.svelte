<script lang="ts">
	import { onDestroy, onMount } from 'svelte';
	import { t } from '$i18n';
	import { goto } from '$app/navigation';
	import { fromStore } from 'svelte/store';
	import {
		Keyboard,
		Database,
		Link2,
		Table,
		LineChart,
		ArrowRight,
	} from '@lucide/svelte';
	import { monitoringStore } from '$stores/monitoring';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import EmptyState from '$components/common/EmptyState.svelte';
	import Skeleton from '$components/common/Skeleton.svelte';
	import {
		formatBytes,
		formatCount,
		formatLatencyMs,
		formatQps,
	} from '$utils/metricsFormat';

	const monitorState = fromStore(monitoringStore);
	// The dashboard consumes the shared monitoring snapshot instead of
	// fetching its own copy, so returning home never fires extra requests.
	const overview = $derived(monitorState.current.snapshots.database);
	const failed = $derived(
		overview === null && monitorState.current.error !== null,
	);

	onMount(() => {
		monitoringStore.start();
		return () => monitoringStore.stop();
	});

	onDestroy(() => monitoringStore.stop());
</script>

<div class="max-w-5xl mx-auto space-y-6 animate-fade-in">
	<!-- Live overview -->
	<PageHeader title={t('app.title')}>
		<button
			type="button"
			class="ui-btn ui-btn-ghost ui-btn-sm"
			onclick={() => goto('/monitoring')}
		>
			{t('home.viewMonitoring')}
			<ArrowRight size={14} />
		</button>
	</PageHeader>

	{#if overview}
		<div class="ui-kpis">
			<!-- Data scale -->
			<div class="ui-kpi">
				<span>{t('home.vertices')}</span>
				<strong>{formatCount(overview.spaces?.total_vertices)}</strong>
				<p class="text-xs text-muted mt-1">
					{t('home.spaces')}: {formatCount(overview.spaces?.count)}
					· {t('home.edges')}:
					{formatCount(overview.spaces?.total_edges)}
				</p>
			</div>
			<!-- Storage -->
			<div class="ui-kpi">
				<span>{t('home.storage')}</span>
				<strong>{formatBytes(overview.storage?.total_size_bytes)}</strong>
				<p class="text-xs text-muted mt-1">
					{t('home.indexSize')}:
					{formatBytes(overview.storage?.index_size_bytes)}
				</p>
			</div>
			<!-- Query performance -->
			<div class="ui-kpi">
				<span>{t('home.queries')}</span>
				<strong>{formatCount(overview.performance?.total_queries)}</strong>
				<p class="text-xs text-muted mt-1">
					{t('home.avgLatency')}:
					{formatLatencyMs(overview.performance?.avg_latency_ms)}
					· {t('home.qps')}:
					{formatQps(overview.performance?.queries_per_second)}
				</p>
			</div>
			<!-- Search -->
			<div class="ui-kpi">
				<span>{t('home.searchQueries')}</span>
				<strong>{formatCount(overview.search?.total_queries)}</strong>
				<p class="text-xs text-muted mt-1">
					{t('home.searchErrors')}:
					{formatCount(overview.search?.total_errors)}
				</p>
			</div>
		</div>
	{:else if failed}
		<EmptyState message={t('home.unavailable')} />
	{:else}
		<div class="ui-kpis" aria-hidden="true">
			{#each [0, 1, 2, 3] as i (i)}
				<div class="ui-kpi">
					<Skeleton width="5rem" height="0.75rem" radius="sm" />
					<Skeleton class="mt-2" width="6rem" height="1.5rem" radius="sm" />
					<Skeleton class="mt-2" width="7rem" height="0.75rem" radius="sm" />
				</div>
			{/each}
		</div>
	{/if}

	<!-- Quick access -->
	<div class="ui-card p-6 animate-slide-up animation-delay-200">
		<h2 class="ui-section-title">
			{t('home.quickAccess')}
		</h2>
		<p class="text-muted mb-4">
			{t('mainPage.selectModule')}
		</p>
		<ul class="space-y-1 text-muted">
			<li>
				<button
					class="w-full text-left flex items-center gap-2 rounded-sm px-2 py-1 hover:bg-hover cursor-pointer transition-colors"
					onclick={() => goto('/console')}
				>
					<span class="text-info"><Keyboard size={18} /></span>
					<strong>{t('sidebar.console')}:</strong>
					{t('mainPage.consoleDesc')}
				</button>
			</li>
			<li>
				<button
					class="w-full text-left flex items-center gap-2 rounded-sm px-2 py-1 hover:bg-hover cursor-pointer transition-colors"
					onclick={() => goto('/schema')}
				>
					<span class="text-info"><Database size={18} /></span>
					<strong>{t('sidebar.schema')}:</strong>
					{t('mainPage.schemaDesc')}
				</button>
			</li>
			<li>
				<button
					class="w-full text-left flex items-center gap-2 rounded-sm px-2 py-1 hover:bg-hover cursor-pointer transition-colors"
					onclick={() => goto('/console')}
				>
					<span class="text-info"><Link2 size={18} /></span>
					<strong>{t('sidebar.graph')}:</strong>
					{t('mainPage.graphDesc')}
				</button>
			</li>
			<li>
				<button
					class="w-full text-left flex items-center gap-2 rounded-sm px-2 py-1 hover:bg-hover cursor-pointer transition-colors"
					onclick={() => goto('/data-browser')}
				>
					<span class="text-info"><Table size={18} /></span>
					<strong>{t('sidebar.dataBrowser')}:</strong>
					{t('mainPage.dataBrowserDesc')}
				</button>
			</li>
			<li>
				<button
					class="w-full text-left flex items-center gap-2 rounded-sm px-2 py-1 hover:bg-hover cursor-pointer transition-colors"
					onclick={() => goto('/monitoring')}
				>
					<span class="text-info"><LineChart size={18} /></span>
					<strong>{t('sidebar.monitoring')}:</strong>
					{t('mainPage.monitoringDesc')}
				</button>
			</li>
		</ul>
	</div>
</div>
