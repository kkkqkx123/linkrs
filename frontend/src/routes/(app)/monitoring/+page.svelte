<script lang="ts">
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import { onDestroy, onMount } from 'svelte';
	import { get, fromStore } from 'svelte/store';
	import { t } from '$i18n';
	import {
		appendAuditLog,
		loadAuditLog,
		type AuditEntry,
	} from '$utils/auditLog';
	import {
		monitoringStore,
		type MonitoringSnapshots,
		type Thresholds,
	} from '$stores/monitoring';
	import PortraitDrawer from '$components/business/monitoring/PortraitDrawer.svelte';
	// Sync management moved to the dedicated /sync page.
	import OpsPanel from '$components/business/monitoring/OpsPanel.svelte';
	import OverviewCards from '$components/business/monitoring/OverviewCards.svelte';
	import RunningQueriesPanel from '$components/business/monitoring/RunningQueriesPanel.svelte';
	import FreezePanel from '$components/business/monitoring/FreezePanel.svelte';
	import SystemPanel from '$components/business/monitoring/SystemPanel.svelte';
	import QueryStatsPanel from '$components/business/monitoring/QueryStatsPanel.svelte';
	import SlowQueryTable from '$components/business/monitoring/SlowQueryTable.svelte';
	import RetrievalPanel from '$components/business/monitoring/RetrievalPanel.svelte';
	import TransactionPanel from '$components/business/monitoring/TransactionPanel.svelte';
	import SearchPanel from '$components/business/monitoring/SearchPanel.svelte';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import { formatCount } from '$utils/metricsFormat';
	import { pageSlice } from '$utils/pagination';
	import { DEFAULT_PAGE_SIZE } from '$config/pagination';
	import { TREND_RANGES, type TrendRange } from '$utils/timeWindow';

	const monitorState = fromStore(monitoringStore);
	const snapshots = $derived(
		monitorState.current.snapshots as MonitoringSnapshots,
	);

	let selectedTrace = $state<string | null>(null);

	const overview = $derived(snapshots.overview);
	const system = $derived(snapshots.system ?? overview?.system ?? null);
	const database = $derived(snapshots.database ?? overview?.database ?? null);
	const queries = $derived(snapshots.queries);
	const search = $derived(snapshots.search);
	const retrieval = $derived(snapshots.retrieval);

	const slowRows = $derived(queries?.slow_queries ?? []);
	const patterns = $derived(queries?.top_patterns ?? []);
	const executors = $derived(queries?.executor_summary ?? []);
	const byIndex = $derived(search?.by_index ?? []);

	const memRatio = $derived.by(() => {
		const used = Number(system?.memory_usage?.used_bytes ?? NaN);
		const total = Number(system?.memory_usage?.total_bytes ?? NaN);
		if (!Number.isFinite(used) || !Number.isFinite(total) || total <= 0)
			return null;
		return used / total;
	});

	const cpuRatio = $derived.by(() => {
		const raw = Number(system?.cpu_usage_percent ?? NaN);
		return Number.isFinite(raw) ? raw / 100 : null;
	});

	function togglePaused() {
		monitoringStore.setPaused(!monitorState.current.paused);
	}

	// Editable thresholds live in the monitoring store (with persistence);
	// the local copy exists only so the inputs can bind, and every change is
	// written back through the store setter.
	let thresholds = $state<Thresholds>({ ...get(monitoringStore).thresholds });

	$effect(() => {
		monitoringStore.setThresholds({ ...thresholds });
	});

	const cpuExceeded = $derived(
		thresholds.cpuEnabled !== false &&
			cpuRatio !== null &&
			cpuRatio * 100 > thresholds.cpuPercent,
	);
	const memExceeded = $derived(
		thresholds.memEnabled !== false &&
			memRatio !== null &&
			memRatio * 100 > thresholds.memPercent,
	);

	// Readonly audit event stream: slow-query events come from the existing
	// query statistics snapshot; maintenance entries come from the local
	// operation log. No server persistence is assumed.
	let auditLog = $state<AuditEntry[]>(loadAuditLog());

	$effect(() => {
		// Reload the local maintenance log whenever a refresh lands so
		// records written by sibling panels appear without new fetching.
		void monitorState.current.lastRefreshAt;
		auditLog = loadAuditLog();
	});

	const auditEvents = $derived.by(() => {
		const slow = slowRows.slice(0, 20).map((row) => ({
			at: monitorState.current.lastRefreshAt ?? Date.now(),
			kind: 'slow-query',
			summary: `${String(row.query)} (${String(row.duration_ms)}ms)`,
			traceId: String(row.trace_id),
		}));
		const local = auditLog.map((entry) => ({
			at: entry.at,
			kind: entry.kind,
			summary: entry.summary,
			traceId: null as string | null,
		}));
		return [...slow, ...local].sort((a, b) => b.at - a.at).slice(0, 50);
	});

	let auditQuery = $state('');
	let auditKind = $state('');
	let auditPage = $state(1);

	const auditKinds = $derived(
		[...new Set(auditEvents.map((event) => event.kind))].sort(),
	);
	const filteredAuditEvents = $derived.by(() => {
		const needle = auditQuery.trim().toLowerCase();
		return auditEvents.filter(
			(event) =>
				(!auditKind || event.kind === auditKind) &&
				(!needle || event.summary.toLowerCase().includes(needle)),
		);
	});
	const auditView = $derived(
		pageSlice(filteredAuditEvents, auditPage, DEFAULT_PAGE_SIZE),
	);
	const auditColumns = $derived([
		{ key: 'time', header: t('monitoring.auditTime'), mono: true },
		{ key: 'kind', header: t('common.type'), mono: true },
		{ key: 'summary', header: t('monitoring.query'), mono: true },
	]);

	function logThreshold(kind: string, summary: string) {
		auditLog = appendAuditLog(kind, summary);
	}

	const AUDIT_KIND_KEYS = {
		threshold: 'monitoring.auditKindThreshold',
		freeze: 'monitoring.auditKindFreeze',
		'query-kill': 'monitoring.auditKindQueryKill',
		'slow-query': 'monitoring.auditKindSlowQuery',
	} as const satisfies Record<string, string>;

	function auditKindLabel(kind: string): string {
		const key = AUDIT_KIND_KEYS[kind as keyof typeof AUDIT_KIND_KEYS];
		return key ? t(key) : kind;
	}

	onMount(() => {
		monitoringStore.start();
		return () => monitoringStore.stop();
	});

	onDestroy(() => monitoringStore.stop());
</script>

<div class="ui-page-doc animate-fade-in">
	<PageHeader title={t('sidebar.monitoring')}>
		{#if monitorState.current.streamStatus === 'live'}
			<span class="ui-status ui-status-ok">
				{t('monitoring.streamLive')}
			</span>
		{:else if monitorState.current.streamStatus === 'connecting'}
			<span class="text-xs text-muted">{t('monitoring.streamConnecting')}</span>
		{:else if monitorState.current.streamStatus === 'unavailable'}
			<span
				class="text-xs text-warning"
				title={t('monitoring.streamUnavailableHint')}
			>
				{t('monitoring.streamUnavailable')}
			</span>
		{/if}
		{#if monitorState.current.lastRefreshAt}
			<span class="text-sm text-muted">
				{t('monitoring.lastRefresh')}: {new Date(
					monitorState.current.lastRefreshAt,
				).toLocaleTimeString()}
			</span>
		{/if}
		<label class="flex items-center gap-1 text-sm text-muted">
			{t('monitoring.range')}
			<select
				class="ui-input ui-input-sm"
				value={monitorState.current.timeRange}
				onchange={(event) =>
					monitoringStore.setTimeRange(event.currentTarget.value as TrendRange)}
			>
				{#each TREND_RANGES as range (range)}
					<option value={range}>{t(`monitoring.range_${range}`)}</option>
				{/each}
			</select>
		</label>
		<button class="ui-btn ui-btn-soft ui-btn-sm" onclick={togglePaused}>
			{monitorState.current.paused
				? t('monitoring.resume')
				: t('monitoring.pause')}
		</button>
		<button
			class="ui-btn ui-btn-primary ui-btn-sm"
			onclick={() => monitoringStore.refresh()}
			disabled={monitorState.current.loading}
		>
			{monitorState.current.loading
				? t('monitoring.loading')
				: t('common.refresh')}
		</button>
	</PageHeader>

	<section class="ui-card px-6 py-4 flex items-center gap-4 flex-wrap text-sm">
		<span class="font-medium text-ink">{t('monitoring.thresholds')}</span>
		<label class="flex items-center gap-1 text-xs text-muted">
			{t('monitoring.cpu')} &gt;
			<input
				type="checkbox"
				bind:checked={thresholds.cpuEnabled}
				onchange={() =>
					logThreshold(
						'threshold',
						t(
							thresholds.cpuEnabled
								? 'monitoring.auditCpuEnabled'
								: 'monitoring.auditCpuDisabled',
							{ value: thresholds.cpuPercent },
						),
					)}
			/>
			<input
				type="number"
				min="1"
				max="100"
				class="basis-16 ui-input ui-input-sm font-mono"
				bind:value={thresholds.cpuPercent}
				onchange={() =>
					logThreshold(
						'threshold',
						t('monitoring.auditCpuUpdated', { value: thresholds.cpuPercent }),
					)}
			/>%
		</label>
		<label class="flex items-center gap-1 text-xs text-muted">
			{t('monitoring.memory')} &gt;
			<input
				type="checkbox"
				bind:checked={thresholds.memEnabled}
				onchange={() =>
					logThreshold(
						'threshold',
						t(
							thresholds.memEnabled
								? 'monitoring.auditMemoryEnabled'
								: 'monitoring.auditMemoryDisabled',
							{ value: thresholds.memPercent },
						),
					)}
			/>
			<input
				type="number"
				min="1"
				max="100"
				class="basis-16 ui-input ui-input-sm font-mono"
				bind:value={thresholds.memPercent}
				onchange={() =>
					logThreshold(
						'threshold',
						t('monitoring.auditMemoryUpdated', { value: thresholds.memPercent }),
					)}
			/>%
		</label>
		<label class="flex items-center gap-1 text-xs text-muted">
			{t('monitoring.slowQueries')} &gt;
			<input
				type="checkbox"
				bind:checked={thresholds.slowEnabled}
				onchange={() =>
					logThreshold(
						'threshold',
						t(
							thresholds.slowEnabled
								? 'monitoring.auditSlowEnabled'
								: 'monitoring.auditSlowDisabled',
							{ value: thresholds.slowMs },
						),
					)}
			/>
			<input
				type="number"
				min="1"
				class="basis-20 ui-input ui-input-sm font-mono"
				bind:value={thresholds.slowMs}
				onchange={() =>
					logThreshold(
						'threshold',
						t('monitoring.auditSlowUpdated', { value: thresholds.slowMs }),
					)}
			/>ms
		</label>
		{#if cpuExceeded || memExceeded}
			<span class="text-xs font-medium text-error">
				{t('monitoring.thresholdExceeded')}
			</span>
		{/if}
	</section>

	{#if monitorState.current.error}
		<div class="ui-alert ui-alert-warn">
			{t('monitoring.loadFailed')}: {monitorState.current.error}
		</div>
	{/if}

	<!-- Overview -->
	<OverviewCards
		{overview}
		{system}
		{database}
		{queries}
		timeRange={monitorState.current.timeRange}
	/>

	<!-- Resources + Storage -->
	<SystemPanel
		{system}
		{database}
		{cpuRatio}
		{memRatio}
		{cpuExceeded}
		{memExceeded}
	/>

	<!-- Running queries and background freeze -->
	<div class="grid md:grid-cols-2 gap-4">
		<RunningQueriesPanel onAudit={logThreshold} />
		<FreezePanel onAudit={logThreshold} />
	</div>

	<!-- Queries -->
	<QueryStatsPanel {queries} {database} {patterns} {executors} />

	<h2 class="ui-section-title">
		{t('monitoring.slowQueries')}
	</h2>
	<SlowQueryTable
		rows={slowRows}
		slowMs={thresholds.slowEnabled === false
			? Number.POSITIVE_INFINITY
			: thresholds.slowMs}
		onselect={(traceId) => (selectedTrace = traceId)}
	/>

	<!-- Transactions + sync summary + search -->
	<div class="grid md:grid-cols-3 gap-4">
		<TransactionPanel {overview} transactionSnapshot={snapshots.transaction} />
		<section class="ui-card p-6">
			<div class="flex items-center justify-between mb-3">
				<h2 class="ui-section-title mb-0">
					{t('monitoring.sync')}
				</h2>
				<a class="ui-btn ui-btn-primary ui-btn-sm" href="/sync">
					{t('sidebar.sync')}
				</a>
			</div>
			<div class="space-y-1 text-sm font-mono">
				<div class="flex justify-between">
					<span class="text-muted">{t('common.status')}</span>
					<span>
						{overview?.sync?.is_running ? t('common.running') : '—'}
					</span>
				</div>
				<div class="flex justify-between">
					<span class="text-muted">{t('monitoring.outbox')}</span>
					<span>
						{formatCount(overview?.sync?.outbox_pending)} /
						{formatCount(overview?.sync?.outbox_retries)} /
						{formatCount(overview?.sync?.outbox_dead_lettered)}
					</span>
				</div>
			</div>
		</section>
		<SearchPanel {search} {byIndex} />
	</div>

	<!-- Retrieval services -->
	<RetrievalPanel {retrieval} />

	<!-- Operations -->
	<OpsPanel />

	<!-- Audit: readonly event stream over query stats plus local maintenance -->
	<section class="ui-card p-6">
		<h2 class="ui-section-title">
			{t('monitoring.audit')}
		</h2>
		<ListToolbar
			bind:search={auditQuery}
			placeholder={t('monitoring.auditSearch')}
			onSearchChange={() => (auditPage = 1)}
		>
			<select
				class="ui-input ui-input-sm"
				aria-label={t('common.type')}
				value={auditKind}
				onchange={(event) => {
					auditKind = event.currentTarget.value;
					auditPage = 1;
				}}
			>
				<option value="">{t('common.all')} · {t('common.type')}</option>
				{#each auditKinds as kind (kind)}
					<option value={kind}>{auditKindLabel(kind)}</option>
				{/each}
			</select>
		</ListToolbar>
		<DataTable
			columns={auditColumns}
			rows={auditView.rows}
			rowKey={(event) =>
				event.traceId ?? `${event.kind}-${event.at}-${event.summary}`}
			total={auditView.total}
			page={auditView.page}
			pageSize={DEFAULT_PAGE_SIZE}
			onPageChange={(next) => (auditPage = next)}
			emptyMessage={t('monitoring.noData')}
		>
			{#snippet cell(column, event)}
				{#if column.key === 'time'}
					<span class="whitespace-nowrap"
						>{new Date(event.at).toLocaleString()}</span
					>
				{:else if column.key === 'kind'}
					{auditKindLabel(event.kind)}
				{:else}
					<span class="break-all">{event.summary}</span>
				{/if}
			{/snippet}
		</DataTable>
	</section>

	<!-- Portrait drawer -->
	{#if selectedTrace}
		<PortraitDrawer
			traceId={selectedTrace}
			onclose={() => (selectedTrace = null)}
		/>
	{/if}
</div>
