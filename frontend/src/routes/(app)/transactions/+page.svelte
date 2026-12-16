<script lang="ts">
	import EmptyState from '$components/common/EmptyState.svelte';
	import DataTable from '$components/common/DataTable.svelte';
	import ListToolbar from '$components/common/ListToolbar.svelte';
	import { onMount } from 'svelte';
	import { t } from '$i18n';
	import PageHeader from '$components/layout/PageHeader.svelte';
	import ConfirmDialog from '$components/common/ConfirmDialog.svelte';
	import TransactionPanel from '$components/business/monitoring/TransactionPanel.svelte';
	import {
		statisticsService,
		type OverviewResponse,
		type TransactionMetrics,
	} from '$services/statistics';
	import {
		operationsService,
		type ActiveTransaction,
		type SavepointInfo,
	} from '$services/operations';
	import { formatLatencyMs } from '$utils/metricsFormat';
	import { pageSlice } from '$utils/pagination';
	import { DEFAULT_PAGE_SIZE } from '$config/pagination';
	import { notificationStore } from '$stores/notification';

	let overview = $state<OverviewResponse | null>(null);
	let transactionSnapshot = $state<TransactionMetrics | null>(null);
	let activeTransactions = $state<ActiveTransaction[]>([]);
	let loading = $state(false);
	let listError = $state<string | null>(null);

	let ownerQuery = $state('');
	let stateFilter = $state('');
	let blockingOnly = $state(false);
	let page = $state(1);

	const stateOptions = $derived(
		[...new Set(activeTransactions.map((txn) => txn.state))].sort(),
	);
	const filteredTransactions = $derived.by(() => {
		const needle = ownerQuery.trim().toLowerCase();
		return activeTransactions.filter((txn) => {
			const matchesOwner =
				!needle || String(txn.owner).toLowerCase().includes(needle);
			const matchesState = !stateFilter || txn.state === stateFilter;
			const matchesBlocking = !blockingOnly || hasBlockingReason(txn);
			return matchesOwner && matchesState && matchesBlocking;
		});
	});
	const view = $derived(
		pageSlice(filteredTransactions, page, DEFAULT_PAGE_SIZE),
	);
	const columns = $derived([
		{ key: 'id', header: 'id' },
		{ key: 'state', header: t('common.status') },
		{ key: 'owner', header: t('monitoring.owner') },
		{ key: 'duration', header: t('monitoring.duration') },
		{ key: 'staged', header: 'staged' },
		{ key: 'undo', header: 'undo' },
		{ key: 'blocking', header: t('monitoring.blocking') },
		{ key: 'actions', header: t('common.actions') },
	]);

	// Savepoint inspector: the table row selects which transaction is expanded.
	let savepointTxn = $state<number | null>(null);
	let savepoints = $state<SavepointInfo[]>([]);
	let savepointName = $state('');
	let savepointBusy = $state(false);

	function reportError(err: unknown) {
		notificationStore.error(
			'notification.requestFailed',
			undefined,
			err instanceof Error ? err.message : undefined,
		);
	}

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

	async function load() {
		loading = true;
		listError = null;
		try {
			const [ov, metrics, txns] = await Promise.all([
				statisticsService.overview(),
				statisticsService.transactionMetrics(),
				operationsService.transactions(),
			]);
			overview = ov;
			transactionSnapshot = metrics;
			activeTransactions = txns;
			if (
				savepointTxn !== null &&
				!txns.some((txn) => txn.transaction_id === savepointTxn)
			) {
				savepointTxn = null;
				savepoints = [];
			} else if (savepointTxn !== null) {
				savepoints = await operationsService.savepoints(savepointTxn);
			}
		} catch (err) {
			listError =
				err instanceof Error ? err.message : t('notification.requestFailed');
			reportError(err);
		} finally {
			loading = false;
		}
	}

	async function beginTransaction() {
		loading = true;
		try {
			const created = await operationsService.beginTransaction();
			savepointTxn = created.transaction_id;
			await load();
		} catch (err) {
			reportError(err);
		} finally {
			loading = false;
		}
	}

	function commitTransaction(id: number) {
		pendingConfirm = {
			title: t('monitoring.commit'),
			message: t('monitoring.confirmCommit', { id: String(id) }),
			run: async () => {
				loading = true;
				try {
					await operationsService.commitTransaction(id);
					await load();
				} catch (err) {
					reportError(err);
				} finally {
					loading = false;
				}
			},
		};
	}

	function rollbackTransaction(id: number) {
		pendingConfirm = {
			title: t('monitoring.rollback'),
			message: t('monitoring.confirmRollback', { id: String(id) }),
			run: async () => {
				loading = true;
				try {
					await operationsService.rollbackTransaction(id);
					await load();
				} catch (err) {
					reportError(err);
				} finally {
					loading = false;
				}
			},
		};
	}

	async function killTransaction(id: number) {
		pendingConfirm = {
			title: t('monitoring.kill'),
			message: t('monitoring.confirmKill', { id: String(id) }),
			run: async () => {
				loading = true;
				try {
					await operationsService.killTransaction(id);
					await load();
				} catch (err) {
					reportError(err);
				} finally {
					loading = false;
				}
			},
		};
	}

	async function retryTransactionOutbox(id: number) {
		pendingConfirm = {
			title: t('monitoring.retryTxnOutbox'),
			message: t('monitoring.confirmRetryTxn', { id: String(id) }),
			run: async () => {
				loading = true;
				try {
					await operationsService.retryTransactionOutbox(id);
					await load();
				} catch (err) {
					reportError(err);
				} finally {
					loading = false;
				}
			},
		};
	}

	async function openSavepoints(id: number) {
		savepointTxn = id;
		savepointBusy = true;
		try {
			savepoints = await operationsService.savepoints(id);
		} catch (err) {
			reportError(err);
		} finally {
			savepointBusy = false;
		}
	}

	async function createSavepoint() {
		if (savepointTxn === null) return;
		savepointBusy = true;
		try {
			await operationsService.createSavepoint(
				savepointTxn,
				savepointName.trim() || undefined,
			);
			savepointName = '';
			savepoints = await operationsService.savepoints(savepointTxn);
		} catch (err) {
			reportError(err);
		} finally {
			savepointBusy = false;
		}
	}

	async function rollbackToSavepoint(savepointId: number) {
		if (savepointTxn === null) return;
		savepointBusy = true;
		try {
			await operationsService.rollbackToSavepoint(savepointTxn, savepointId);
			savepoints = await operationsService.savepoints(savepointTxn);
			await load();
		} catch (err) {
			reportError(err);
		} finally {
			savepointBusy = false;
		}
	}

	async function releaseSavepoint(savepointId: number) {
		if (savepointTxn === null) return;
		savepointBusy = true;
		try {
			await operationsService.releaseSavepoint(savepointTxn, savepointId);
			savepoints = await operationsService.savepoints(savepointTxn);
		} catch (err) {
			reportError(err);
		} finally {
			savepointBusy = false;
		}
	}

	function hasBlockingReason(tx: ActiveTransaction): boolean {
		return (
			tx.blocking_reason !== null &&
			tx.blocking_reason !== undefined &&
			String(tx.blocking_reason).length > 0
		);
	}

	onMount(load);
</script>

<div class="ui-page-doc animate-fade-in">
	<PageHeader title={t('sidebar.transactions')}>
		<button
			class="ui-btn ui-btn-primary ui-btn-sm"
			onclick={beginTransaction}
			disabled={loading}
		>
			{t('monitoring.beginTransaction')}
		</button>
		<button class="ui-btn ui-btn-sm" onclick={load} disabled={loading}>
			{loading ? t('monitoring.loading') : t('common.refresh')}
		</button>
	</PageHeader>

	<TransactionPanel
		{overview}
		{transactionSnapshot}
		transactions={activeTransactions}
		onKill={killTransaction}
	/>

	<section class="ui-card p-6">
		<h3 class="ui-section-title">
			{t('monitoring.activeTransactions')} ({activeTransactions.length})
		</h3>
		<ListToolbar
			bind:search={ownerQuery}
			placeholder={t('monitoring.owner')}
			onSearchChange={() => (page = 1)}
		>
			<select
				class="ui-input ui-input-sm"
				aria-label={t('common.status')}
				value={stateFilter}
				onchange={(event) => {
					stateFilter = event.currentTarget.value;
					page = 1;
				}}
			>
				<option value="">{t('common.all')} · {t('common.status')}</option>
				{#each stateOptions as option (option)}
					<option value={option}>{option}</option>
				{/each}
			</select>
			<label class="flex items-center gap-1 text-xs text-muted">
				<input
					type="checkbox"
					checked={blockingOnly}
					onchange={(event) => {
						blockingOnly = event.currentTarget.checked;
						page = 1;
					}}
				/>
				{t('monitoring.blocking')}
			</label>
		</ListToolbar>
		<DataTable
			dense
			{columns}
			rows={view.rows}
			rowKey={(txn) => txn.transaction_id}
			total={view.total}
			page={view.page}
			pageSize={DEFAULT_PAGE_SIZE}
			onPageChange={(next) => (page = next)}
			emptyMessage={t('monitoring.noData')}
			error={listError}
		>
			{#snippet cell(column, txn)}
				{#if column.key === 'id'}
					<span class="ui-copyable">{txn.transaction_id}</span>
				{:else if column.key === 'state'}
					{txn.state}
				{:else if column.key === 'owner'}
					{txn.owner}
				{:else if column.key === 'duration'}
					{formatLatencyMs(txn.elapsed_ms)}
				{:else if column.key === 'staged'}
					{txn.staged_bytes}
				{:else if column.key === 'undo'}
					{txn.undo_bytes}
				{:else if column.key === 'blocking'}
					{hasBlockingReason(txn) ? String(txn.blocking_reason) : '—'}
				{:else}
					<div class="flex flex-wrap gap-2">
						<button
							class="ui-link"
							onclick={() => commitTransaction(txn.transaction_id)}
							disabled={loading}
						>
							{t('monitoring.commit')}
						</button>
						<button
							class="ui-link"
							onclick={() => rollbackTransaction(txn.transaction_id)}
							disabled={loading}
						>
							{t('monitoring.rollback')}
						</button>
						<button
							class="ui-link"
							onclick={() => openSavepoints(txn.transaction_id)}
							disabled={savepointBusy}
						>
							{t('monitoring.savepoints')}
						</button>
						<button
							class="ui-link-danger"
							onclick={() => killTransaction(txn.transaction_id)}
							disabled={loading}
						>
							{t('monitoring.kill')}
						</button>
						{#if hasBlockingReason(txn)}
							<button
								class="ui-link"
								onclick={() => retryTransactionOutbox(txn.transaction_id)}
								disabled={loading}
							>
								{t('monitoring.retryTxnOutbox')}
							</button>
						{/if}
					</div>
				{/if}
			{/snippet}
		</DataTable>
	</section>

	{#if savepointTxn !== null}
		<section class="ui-card p-6">
			<h3 class="ui-section-title">
				{t('monitoring.savepoints')} · #{savepointTxn}
			</h3>
			<div class="flex flex-wrap items-end gap-2">
				<label class="ui-field">
					{t('monitoring.savepointName')}
					<input
						class="ui-input ui-input-sm font-mono"
						bind:value={savepointName}
						placeholder="sp1"
					/>
				</label>
				<button
					class="ui-btn ui-btn-primary ui-btn-sm"
					onclick={createSavepoint}
					disabled={savepointBusy}
				>
					{t('monitoring.createSavepoint')}
				</button>
			</div>
			{#if savepoints.length === 0}
				<EmptyState message={t('monitoring.noSavepoints')} />
			{:else}
				<ul class="mt-4 space-y-1 text-xs font-mono">
					{#each savepoints as savepoint (savepoint.id)}
						<li class="flex items-center justify-between gap-2">
							<span
								>#{savepoint.id}
								{savepoint.name ?? '—'}
								{savepoint.created_at}</span
							>
							<span class="flex gap-2">
								<button
									class="ui-link"
									onclick={() => rollbackToSavepoint(savepoint.id)}
									disabled={savepointBusy}
								>
									{t('monitoring.rollbackToSavepoint')}
								</button>
								<button
									class="ui-link-danger"
									onclick={() => releaseSavepoint(savepoint.id)}
									disabled={savepointBusy}
								>
									{t('monitoring.releaseSavepoint')}
								</button>
							</span>
						</li>
					{/each}
				</ul>
			{/if}
		</section>
	{/if}
</div>

<ConfirmDialog
	open={pendingConfirm !== null}
	title={pendingConfirm?.title ?? ''}
	message={pendingConfirm?.message ?? ''}
	danger
	busy={loading}
	onConfirm={confirmPending}
	onClose={() => (pendingConfirm = null)}
/>
