<script lang="ts">
	import { onMount } from 'svelte';
	import DataTable from '$components/common/DataTable.svelte';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import { t } from '$i18n';
	import { queryService } from '$services/query';
	import { notificationStore } from '$stores/notification';
	import { parseQueryResult } from '$utils/parseData';

	interface RunningQueryRow {
		query_id: number | string;
		session_id: number | string;
		user_name?: string | null;
		space_name?: string | null;
		status?: string | null;
		duration_ms?: number | string | null;
		query?: string | null;
	}

	let {
		onAudit,
	}: {
		onAudit?: (kind: string, summary: string) => void;
	} = $props();

	let rows = $state<RunningQueryRow[]>([]);
	let loading = $state(false);
	let error = $state<string | null>(null);
	let pendingKill = $state<RunningQueryRow | null>(null);

	const columns = $derived([
		{ key: 'query_id', header: t('monitoring.queryId'), mono: true },
		{ key: 'session_id', header: t('monitoring.sessionId'), mono: true },
		{ key: 'user_name', header: t('common.username') },
		{ key: 'space_name', header: t('users.space') },
		{ key: 'duration_ms', header: t('monitoring.duration'), mono: true },
		{ key: 'query', header: t('monitoring.query'), mono: true },
		{ key: 'actions', header: t('common.actions') },
	]);

	async function loadRunning() {
		loading = true;
		error = null;
		try {
			const response = await queryService.listRunning();
			const parsed = parseQueryResult(response);
			rows = (parsed?.rows ?? []) as unknown as RunningQueryRow[];
		} catch (err) {
			error =
				err instanceof Error
					? err.message
					: t('monitoring.runningQueriesLoadFailed');
		} finally {
			loading = false;
		}
	}

	async function confirmKill() {
		const target = pendingKill;
		pendingKill = null;
		if (!target) return;
		loading = true;
		try {
			await queryService.killRunning(
				Number(target.session_id),
				Number(target.query_id),
			);
			notificationStore.success('monitoring.killQuerySuccess');
			onAudit?.(
				'query-kill',
				`query ${String(target.query_id)} on session ${String(target.session_id)}`,
			);
			await loadRunning();
		} catch (err) {
			notificationStore.error(
				'notification.requestFailed',
				undefined,
				err instanceof Error ? err.message : undefined,
			);
		} finally {
			loading = false;
		}
	}

	onMount(loadRunning);
</script>

<section class="ui-card p-6">
	<div class="flex items-center justify-between mb-3 gap-2">
		<h2 class="ui-section-title mb-0">
			{t('monitoring.runningQueries')}
		</h2>
		<button
			class="ui-btn ui-btn-soft ui-btn-sm"
			onclick={loadRunning}
			disabled={loading}
		>
			{loading ? t('common.loading') : t('common.refresh')}
		</button>
	</div>
	<DataTable
		{columns}
		rows={rows}
		rowKey={(row) => `${String(row.session_id)}-${String(row.query_id)}`}
		{loading}
		{error}
		emptyMessage={t('monitoring.runningQueriesEmpty')}
		dense
	>
		{#snippet cell(column, row)}
			{#if column.key === 'query_id'}
				<span class="ui-copyable">{row.query_id}</span>
			{:else if column.key === 'session_id'}
				<span class="ui-copyable">{row.session_id}</span>
			{:else if column.key === 'user_name'}
				{row.user_name ?? '—'}
			{:else if column.key === 'space_name'}
				{row.space_name ?? '—'}
			{:else if column.key === 'duration_ms'}
				{row.duration_ms !== null && row.duration_ms !== undefined
					? `${String(row.duration_ms)} ms`
					: '—'}
			{:else if column.key === 'query'}
				<span class="break-all">{row.query ?? '—'}</span>
			{:else}
				<button
					class="ui-btn ui-btn-danger-outline ui-btn-xs"
					onclick={() => (pendingKill = row)}
					disabled={loading}
				>
					{t('monitoring.kill')}
				</button>
			{/if}
		{/snippet}
	</DataTable>
</section>

<ConfirmDialog
	open={pendingKill !== null}
	title={t('monitoring.killQueryTitle')}
	message={t('monitoring.killQueryConfirm', {
		qid: String(pendingKill?.query_id ?? ''),
		sid: String(pendingKill?.session_id ?? ''),
	})}
	danger
	busy={loading}
	onConfirm={confirmKill}
	onClose={() => (pendingKill = null)}
/>
