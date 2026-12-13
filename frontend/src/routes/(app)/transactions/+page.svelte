<script lang="ts">
	import EmptyState from '$components/common/EmptyState.svelte';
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
	import { notificationStore } from '$stores/notification';

	let overview = $state<OverviewResponse | null>(null);
	let transactionSnapshot = $state<TransactionMetrics | null>(null);
	let activeTransactions = $state<ActiveTransaction[]>([]);
	let loading = $state(false);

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
		{#if activeTransactions.length === 0}
			<EmptyState message={t('monitoring.noData')} />
		{:else}
			<div class="overflow-x-auto">
				<table class="ui-table ui-table-dense min-w-full font-mono">
					<thead>
						<tr>
							<th>id</th>
							<th>{t('common.status')}</th>
							<th>owner</th>
							<th>{t('monitoring.duration')}</th>
							<th>staged</th>
							<th>undo</th>
							<th>{t('monitoring.blocking')}</th>
							<th>{t('common.actions')}</th>
						</tr>
					</thead>
					<tbody>
						{#each activeTransactions as txn (txn.transaction_id)}
							<tr>
								<td>{txn.transaction_id}</td>
								<td>{txn.state}</td>
								<td>{txn.owner}</td>
								<td>{formatLatencyMs(txn.elapsed_ms)}</td>
								<td>{txn.staged_bytes}</td>
								<td>{txn.undo_bytes}</td>
								<td
									>{hasBlockingReason(txn)
										? String(txn.blocking_reason)
										: '—'}</td
								>
								<td class="flex flex-wrap gap-2">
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
								</td>
							</tr>
						{/each}
					</tbody>
				</table>
			</div>
		{/if}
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
