<script lang="ts">
	import { onMount } from 'svelte';
	import { t } from '$i18n';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import {
		syncService,
		type SyncStatusResponse,
		type DeadLetterRow,
		type DegradedRangeRow,
	} from '$services/sync';
	import {
		formatBytes,
		formatCount,
		formatLatencyMs,
		formatLatencyUs,
	} from '$utils/metricsFormat';
	import { describeError, reportError } from '$utils/errorReport';

	let {
		overview,
		syncSnapshot,
	}: {
		overview: {
			sync?: {
				is_running?: unknown;
				outbox_pending?: unknown;
				outbox_retries?: unknown;
				outbox_dead_lettered?: unknown;
			};
		} | null;
		syncSnapshot: SyncStatusResponse | null;
	} = $props();

	let syncLoading = $state(false);
	let syncError = $state<string | null>(null);
	let syncMessage = $state<string | null>(null);
	let syncDiagnostics = $state('');
	let syncStatus = $state<SyncStatusResponse | null>(null);
	let retentionText = $state('');
	let clearTarget = $state('');
	let clearIndexId = $state('');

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
	let clearGeneration = $state('');
	let clearStartLsn = $state('');
	let clearEndLsn = $state('');

	// Dead-letter triage state: filters + pagination + row data.
	let filterTarget = $state('');
	let filterIndexId = $state('');
	let filterGeneration = $state('');
	let page = $state(1);
	const PAGE_SIZE = 20;
	let deadRows = $state<DeadLetterRow[]>([]);
	let degradedRows = $state<DegradedRangeRow[]>([]);
	let degradedFilter = $state('');

	// The backend does not report a dead-letter total, so a full page is the
	// only signal that another page may exist.
	const hasMoreDeadLetters = $derived(deadRows.length === PAGE_SIZE);
	const filteredDegradedRows = $derived.by(() => {
		const needle = degradedFilter.trim().toLowerCase();
		if (!needle) return degradedRows;
		return degradedRows.filter((row) =>
			String(row.target ?? '')
				.toLowerCase()
				.includes(needle),
		);
	});

	function stringifyPayload(payload: unknown): string {
		try {
			return JSON.stringify(payload, null, 2);
		} catch {
			return String(payload ?? '');
		}
	}

	const statusLabelKeys = {
		is_running: 'monitoring.statusIsRunning',
		outbox_pending: 'monitoring.statusOutboxPending',
		outbox_leased: 'monitoring.statusOutboxLeased',
		outbox_retries: 'monitoring.statusOutboxRetries',
		outbox_dead_lettered: 'monitoring.statusOutboxDeadLettered',
		outbox_persist_operations: 'monitoring.statusOutboxPersistOps',
		outbox_lock_wait_nanos: 'monitoring.statusOutboxLockWait',
		outbox_oldest_event_age_ms: 'monitoring.statusOldestAge',
		outbox_write_amplification_bytes: 'monitoring.statusOutboxWriteAmp',
		dlq_size: 'monitoring.statusDlqSize',
		unrecovered_dlq_size: 'monitoring.statusUnrecoveredDlq',
	} as const;

	type StatusField = keyof typeof statusLabelKeys;

	// Gauges are grouped by concern so one row carries a whole family of
	// related counters instead of a single number.
	const statusGroups = [
		{
			key: 'worker',
			label: 'monitoring.statusIsRunning',
			fields: ['is_running'],
		},
		{
			key: 'queue',
			label: 'monitoring.statusGroupQueue',
			fields: [
				'outbox_pending',
				'outbox_leased',
				'outbox_retries',
				'outbox_dead_lettered',
			],
		},
		{
			key: 'cost',
			label: 'monitoring.statusGroupCost',
			fields: [
				'outbox_oldest_event_age_ms',
				'outbox_lock_wait_nanos',
				'outbox_persist_operations',
				'outbox_write_amplification_bytes',
			],
		},
		{
			key: 'dlq',
			label: 'monitoring.statusGroupDlq',
			fields: ['dlq_size', 'unrecovered_dlq_size'],
		},
	] as const satisfies readonly {
		key: string;
		label: string;
		fields: readonly StatusField[];
	}[];

	// Gauge values merge by priority: the panel's own status fetch first, then
	// the page snapshot, then the overview summary. Missing gauges render as an
	// em dash, and only the running state carries a tone so a stopped worker is
	// never confused with a missing snapshot.
	function statusField(key: StatusField): {
		label: string;
		value: string;
		tone: 'success' | 'error' | null;
	} {
		const sources = [syncStatus, syncSnapshot, overview?.sync];
		const value = sources
			.map((src) =>
				src && typeof src === 'object'
					? (src as Record<string, unknown>)[key]
					: undefined,
			)
			.find((v) => v !== undefined && v !== null);
		let rendered = '—';
		let tone: 'success' | 'error' | null = null;
		if (key === 'is_running') {
			if (value === true) {
				rendered = t('common.running');
				tone = 'success';
			} else if (value === false) {
				rendered = t('common.stopped');
				tone = 'error';
			}
		} else if (key === 'outbox_lock_wait_nanos') {
			rendered =
				typeof value === 'number' ? formatLatencyUs(value / 1000) : '—';
		} else if (key === 'outbox_oldest_event_age_ms') {
			rendered = formatLatencyMs(value);
		} else if (key === 'outbox_write_amplification_bytes') {
			rendered = formatBytes(value);
		} else {
			rendered = formatCount(value);
		}
		return { label: t(statusLabelKeys[key]), value: rendered, tone };
	}

	function deadLetterParams() {
		return {
			target: filterTarget.trim() || undefined,
			index_id: filterIndexId.trim() ? Number(filterIndexId) : undefined,
			generation: filterGeneration.trim()
				? Number(filterGeneration)
				: undefined,
			limit: PAGE_SIZE,
			offset: (page - 1) * PAGE_SIZE,
		};
	}

	async function loadSyncDiagnostics() {
		syncLoading = true;
		syncError = null;
		syncMessage = null;
		try {
			const [status, diagnostics, dead, degraded, retention] =
				await Promise.all([
					syncService.status(),
					syncService.diagnostics(),
					syncService.deadLetterRows(deadLetterParams()),
					syncService.degradedRangeRows(),
					syncService.retentionStatus(),
				]);
			syncStatus = status;
			syncDiagnostics = stringifyPayload(diagnostics);
			deadRows = dead;
			degradedRows = degraded;
			retentionText = stringifyPayload(retention);
		} catch (err) {
			syncError = describeError(err) ?? t('notification.requestFailed');
			reportError(err);
		} finally {
			syncLoading = false;
		}
	}

	async function applyDeadLetterFilter() {
		page = 1;
		await loadSyncDiagnostics();
	}

	async function changeDeadLetterPage(next: number) {
		page = Math.max(1, next);
		await loadSyncDiagnostics();
	}

	async function retryOutbox() {
		syncLoading = true;
		syncError = null;
		try {
			const result = await syncService.retryOutbox();
			syncMessage = stringifyPayload(result);
			await loadSyncDiagnostics();
		} catch (err) {
			syncError = describeError(err) ?? t('notification.requestFailed');
			reportError(err);
		} finally {
			syncLoading = false;
		}
	}

	async function requeueDeadLetters() {
		pendingConfirm = {
			title: t('monitoring.requeueDeadLetters'),
			message: t('monitoring.confirmRequeueAll'),
			run: async () => {
				syncLoading = true;
				syncError = null;
				try {
					const result = await syncService.requeue({ limit: 100 });
					syncMessage = stringifyPayload(result);
					await loadSyncDiagnostics();
				} catch (err) {
					syncError = describeError(err) ?? t('notification.requestFailed');
					reportError(err);
				} finally {
					syncLoading = false;
				}
			},
		};
	}

	async function requeueRow(row: DeadLetterRow) {
		const id = Number((row as Record<string, unknown>).event_id);
		if (!Number.isInteger(id)) {
			syncError = t('notification.requestFailed');
			return;
		}
		pendingConfirm = {
			title: t('monitoring.requeueDeadLetters'),
			message: t('monitoring.confirmRequeueRow', { id: String(id) }),
			run: async () => {
				syncLoading = true;
				syncError = null;
				try {
					const result = await syncService.requeue({ event_ids: [id] });
					syncMessage = stringifyPayload(result);
					await loadSyncDiagnostics();
				} catch (err) {
					syncError = describeError(err) ?? t('notification.requestFailed');
					reportError(err);
				} finally {
					syncLoading = false;
				}
			},
		};
	}

	async function runRetention() {
		syncLoading = true;
		syncError = null;
		try {
			const result = await syncService.retentionRun();
			syncMessage = stringifyPayload(result);
			await loadSyncDiagnostics();
		} catch (err) {
			syncError = describeError(err) ?? t('notification.requestFailed');
			reportError(err);
		} finally {
			syncLoading = false;
		}
	}

	async function clearDegradedRange() {
		const indexId = Number(clearIndexId);
		const generation = Number(clearGeneration);
		const startLsn = Number(clearStartLsn);
		const endLsn = Number(clearEndLsn);
		if (
			!clearTarget.trim() ||
			![indexId, generation, startLsn, endLsn].every(
				(n) => Number.isInteger(n) && n >= 0,
			)
		) {
			syncError = t('monitoring.clearDegradedInvalid');
			return;
		}
		pendingConfirm = {
			title: t('monitoring.clearDegraded'),
			message: t('monitoring.confirmClearDegraded', { id: clearTarget }),
			run: async () => {
				syncLoading = true;
				syncError = null;
				try {
					const result = await syncService.clearDegraded({
						target: clearTarget.trim(),
						index_id: indexId,
						generation,
						start_lsn: startLsn,
						end_lsn: endLsn,
					});
					syncMessage = stringifyPayload(result);
					await loadSyncDiagnostics();
				} catch (err) {
					syncError = describeError(err) ?? t('notification.requestFailed');
					reportError(err);
				} finally {
					syncLoading = false;
				}
			},
		};
	}

	function cellText(row: Record<string, unknown>, key: string): string {
		const value = row[key];
		if (value === null || value === undefined) return '—';
		return String(value);
	}

	// Page hosts keep a single refresh control; they call `reload` to
	// refresh panel data together with the page-level overview.
	export function reload() {
		return loadSyncDiagnostics();
	}

	onMount(loadSyncDiagnostics);
</script>

<section class="ui-card p-6">
	<div class="flex flex-wrap items-center justify-between gap-2 mb-4">
		<h2 class="ui-section-title mb-0">{t('common.status')}</h2>
		<button
			class="ui-btn ui-btn-primary ui-btn-sm"
			onclick={retryOutbox}
			disabled={syncLoading}
		>
			{t('monitoring.retryOutbox')}
		</button>
	</div>
	<ul class="ui-kv-list text-sm">
		{#each statusGroups as group (group.key)}
			<li>
				<span class="text-muted">{t(group.label)}</span>
				<span class="flex flex-wrap items-baseline justify-end gap-x-5 gap-y-1">
					{#each group.fields as field (field)}
						{@const item = statusField(field)}
						<span class="whitespace-nowrap">
							{#if group.fields.length > 1}
								<span class="text-xs text-muted">{item.label}</span>
							{/if}
							{#if item.tone}
								<span
									class="ml-1 font-mono ui-status {item.tone === 'success'
										? 'ui-status-ok'
										: 'ui-status-bad'}"
								>
									{item.value}
								</span>
							{:else}
								<span class="ml-1 font-mono text-ink">{item.value}</span>
							{/if}
						</span>
					{/each}
				</span>
			</li>
		{/each}
	</ul>
	{#if syncError}
		<p class="ui-error-text mt-2">{syncError}</p>
	{/if}
	{#if syncMessage}
		<pre class="ui-pre ui-pre-sm mt-2">{syncMessage}</pre>
	{/if}
</section>

<section class="ui-card p-6">
	<div class="flex flex-wrap items-center justify-between gap-2 mb-3">
		<h2 class="ui-section-title mb-0">{t('monitoring.deadLetters')}</h2>
		<button
			class="ui-btn ui-btn-warn ui-btn-xs"
			onclick={requeueDeadLetters}
			disabled={syncLoading}
		>
			{t('monitoring.requeueAll')}
		</button>
	</div>
	<ListToolbar>
		<input
			class="ui-input ui-input-xs"
			placeholder={t('monitoring.dlqFilterTarget')}
			bind:value={filterTarget}
		/>
		<input
			class="ui-input ui-input-xs"
			placeholder={t('monitoring.dlqFilterIndex')}
			inputmode="numeric"
			bind:value={filterIndexId}
		/>
		<input
			class="ui-input ui-input-xs"
			placeholder={t('monitoring.dlqFilterGeneration')}
			inputmode="numeric"
			bind:value={filterGeneration}
		/>
		{#snippet actions()}
			<button
				class="ui-btn ui-btn-ghost ui-btn-xs"
				onclick={applyDeadLetterFilter}
				disabled={syncLoading}
			>
				{t('monitoring.applyFilter')}
			</button>
		{/snippet}
	</ListToolbar>
	<DataTable
		dense
		columns={[
			{ key: 'event_id', header: 'event_id', mono: true },
			{ key: 'target', header: 'target', mono: true },
			{ key: 'index_id', header: 'index_id', mono: true },
			{ key: 'generation', header: 'generation', mono: true },
			{ key: 'lsn', header: 'lsn', mono: true },
			{ key: 'attempts', header: 'attempts', mono: true },
			{ key: 'last_error', header: 'last_error', mono: true },
			{ key: 'actions', header: t('common.actions') },
		]}
		rows={deadRows}
		rowKey={(row) =>
			String(
				row.event_id ??
					`${String(row.target)}-${String(row.index_id)}-${String(row.lsn)}`,
			)}
		{page}
		pageSize={PAGE_SIZE}
		hasMore={hasMoreDeadLetters}
		onPageChange={changeDeadLetterPage}
		loading={syncLoading}
		error={syncError}
		emptyMessage={t('monitoring.noData')}
	>
		{#snippet cell(column, row)}
			{#if column.key === 'last_error'}
				<span class="block max-w-48 truncate"
					>{cellText(row as Record<string, unknown>, 'last_error')}</span
				>
			{:else if column.key === 'actions'}
				<button
					class="ui-link"
					onclick={() => requeueRow(row)}
					disabled={syncLoading}
				>
					{t('monitoring.requeueRow')}
				</button>
			{:else}
				{cellText(row as Record<string, unknown>, column.key)}
			{/if}
		{/snippet}
	</DataTable>
</section>

<section class="ui-card p-6">
	<h2 class="ui-section-title">{t('monitoring.degradedRanges')}</h2>
	<ListToolbar
		bind:search={degradedFilter}
		placeholder={t('monitoring.degradedFilterTarget')}
	/>
	<DataTable
		dense
		columns={[
			{ key: 'target', header: 'target', mono: true },
			{ key: 'index_id', header: 'index_id', mono: true },
			{ key: 'generation', header: 'generation', mono: true },
			{ key: 'start_lsn', header: 'start_lsn', mono: true },
			{ key: 'end_lsn', header: 'end_lsn', mono: true },
		]}
		rows={filteredDegradedRows}
		rowKey={(row) =>
			`${String(row.target)}-${String(row.index_id)}-${String(
				row.generation,
			)}-${String(row.start_lsn)}-${String(row.end_lsn)}`}
		emptyMessage={t('monitoring.noData')}
	>
		{#snippet cell(column, row)}
			{cellText(row as Record<string, unknown>, column.key)}
		{/snippet}
	</DataTable>
	<div class="grid grid-cols-2 gap-1 mt-3 max-w-xl">
		<input
			class="ui-input ui-input-xs"
			placeholder="target"
			bind:value={clearTarget}
		/>
		<input
			class="ui-input ui-input-xs"
			placeholder="index_id"
			inputmode="numeric"
			bind:value={clearIndexId}
		/>
		<input
			class="ui-input ui-input-xs"
			placeholder="generation"
			inputmode="numeric"
			bind:value={clearGeneration}
		/>
		<input
			class="ui-input ui-input-xs"
			placeholder="start_lsn"
			inputmode="numeric"
			bind:value={clearStartLsn}
		/>
		<input
			class="ui-input ui-input-xs col-span-2"
			placeholder="end_lsn"
			inputmode="numeric"
			bind:value={clearEndLsn}
		/>
	</div>
	<button
		class="ui-btn ui-btn-danger ui-btn-sm mt-2"
		onclick={clearDegradedRange}
		disabled={syncLoading}
	>
		{t('monitoring.clearDegraded')}
	</button>
</section>

<div class="grid gap-3 md:grid-cols-2">
	<section class="ui-card p-6">
		<h2 class="ui-section-title">{t('monitoring.diagnostics')}</h2>
		{#if syncDiagnostics}
			<pre class="ui-pre ui-pre-sm">{syncDiagnostics}</pre>
		{:else}
			<p class="text-sm text-muted">{t('monitoring.noData')}</p>
		{/if}
	</section>
	<section class="ui-card p-6">
		<div class="flex flex-wrap items-center justify-between gap-2 mb-3">
			<h2 class="ui-section-title mb-0">{t('monitoring.retention')}</h2>
			<button
				class="ui-btn ui-btn-soft ui-btn-xs"
				onclick={runRetention}
				disabled={syncLoading}
			>
				{t('monitoring.runRetention')}
			</button>
		</div>
		{#if retentionText}
			<pre class="ui-pre ui-pre-sm">{retentionText}</pre>
		{:else}
			<p class="text-sm text-muted">{t('monitoring.noData')}</p>
		{/if}
	</section>
</div>

<ConfirmDialog
	open={pendingConfirm !== null}
	title={pendingConfirm?.title ?? ''}
	message={pendingConfirm?.message ?? ''}
	danger
	busy={syncLoading}
	onConfirm={confirmPending}
	onClose={() => (pendingConfirm = null)}
/>
